use ion_session::{Item, Seq};
use std::time::{Duration, Instant};

use crate::{
    Key, Viewport,
    view::{Anchor, Hit, live_hits, normalize},
};

use super::TuiApp;

pub(crate) mod log;
mod query;
mod reader;
pub(super) mod selection;
pub(super) use reader::Reader;

pub(super) mod shortcuts;
use shortcuts::Shortcut;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Committed {
    width: u16,
    thinking: bool,
    artifacts: u64,
}

#[derive(Default)]
pub(super) struct Search {
    // History has one transient header slot; feedback yields to the next input.
    feedback: Option<String>,
    query_error: Option<&'static str>,
    query: String,
    jump: bool,
    steps: isize,
    preview_pending: bool,
    next: usize,
    from_composer: bool,
    committed: Vec<Hit>,
    /// Item-level hits from the paged full-content scan, in journal order.
    full: Option<Full>,
    live: Vec<Hit>,
    selected: usize,
    // Selected source and match number within it before reflow or commit.
    restore: Option<(Anchor, usize)>,
    scanned: Option<Committed>,
    live_dirty: bool,
}

struct Full {
    cursor: Seq,
    hits: Vec<Hit>,
    page: Page,
}

enum Page {
    Ready,
    Reading(reader::Pending),
    Complete,
    Failed,
}

impl Search {
    pub(super) fn ready(&mut self) -> bool {
        self.preview_pending
            || self
                .full
                .as_mut()
                .and_then(Full::pending)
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
    fn item_hits(&self, anchor: Anchor) -> (usize, &[Hit]) {
        let mut base = 0;
        for section in [
            self.committed.as_slice(),
            self.full_hits(),
            self.live.as_slice(),
        ] {
            let start = section.partition_point(|h| h.item() < anchor.item());
            let rest = &section[start..];
            let count = rest.partition_point(|h| h.item() == anchor.item());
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

    fn move_by(&mut self, steps: isize) {
        if self.len() != 0 {
            self.selected =
                (self.selected as isize + steps).rem_euclid(self.len() as isize) as usize;
        }
    }

    fn full_hits(&self) -> &[Hit] {
        self.full.as_ref().map_or(&[], |f| &f.hits)
    }

    pub fn header(&self, w: u16) -> String {
        if let Some(msg) = self.feedback.as_deref().or(self.query_error) {
            return crate::display::clip(msg, w);
        }
        let at = self.hit().map_or(0, |_| self.selected + 1);
        let n = self.len();
        if self
            .full
            .as_ref()
            .is_some_and(|f| matches!(f.page, Page::Failed))
        {
            return query::bar(
                &self.query,
                &format!("{at}/{n} · incomplete"),
                &format!("{at}/{n}!"),
                w,
            );
        }
        let more = self.preview_pending || self.full.as_ref().is_some_and(|f| !f.finished());
        let flag = if more { "+" } else { "" };
        let count = format!("{at}/{n}{flag}");
        query::bar(&self.query, &count, &count, w)
    }

    fn insert(&mut self, text: &str) {
        match query::insert(&mut self.query, text) {
            Ok(()) => self.query_changed(),
            Err(msg) => self.query_error = Some(msg),
        }
    }

    fn query_changed(&mut self) {
        self.query_error = None;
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
    fn pending(&mut self) -> Option<&mut reader::Pending> {
        match &mut self.page {
            Page::Reading(pending) => Some(pending),
            _ => None,
        }
    }

    fn finished(&self) -> bool {
        matches!(self.page, Page::Complete | Page::Failed)
    }

    fn advance(
        &mut self,
        reader: &mut Reader,
        query: &str,
        rev: Seq,
        items: &[Item],
        viewport: &mut Viewport,
        previews: &[Hit],
    ) {
        match &mut self.page {
            Page::Failed => return,
            Page::Reading(pending) => {
                if !pending.ready() {
                    return;
                }
                let Some(page) = pending.result.take().flatten() else {
                    // A dropped reply is not an empty page. Keep the last
                    // confirmed cursor and hits until a fresh search.
                    self.page = Page::Failed;
                    return;
                };
                // New commits since dispatch belong to the next scan.
                self.cursor = page.next.unwrap_or(pending.through);
                for seq in page.hits {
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
            Page::Ready | Page::Complete => {}
        }
        self.page = if self.cursor >= rev {
            Page::Complete
        } else {
            reader
                .request(query, self.cursor, rev)
                .map_or(Page::Ready, Page::Reading)
        };
    }
}

impl TuiApp {
    pub(super) fn dismiss_feedback(&mut self) {
        if self
            .session
            .search
            .as_ref()
            .is_some_and(|s| s.feedback.is_some())
        {
            self.session.search = None;
            self.session.scheduler.immediate();
        }
    }

    pub(super) fn revise_visible(&mut self) {
        self.set_view_geometry();
        let h = self.history_height();
        let Some(item) = self
            .session
            .viewport
            .first_visible(self.session.transcript.items(), &self.session.live_rows, h)
            .filter(|item| self.session.transcript.change_paths(item.id).is_some())
        else {
            return self.feedback("Scroll to an edit or write to revise it");
        };
        let id = item.id;
        self.set_mode(self.ui.previous);
        self.open_change(id, true);
    }

    pub(super) fn copy_item(&mut self) {
        use crate::screen::CLIPBOARD_LIMIT;
        use ion_session::ItemKind;

        if self.session.transcript.rev() < self.session.replay_through {
            return self.feedback("Session history is loading · Try again");
        }
        self.set_view_geometry();
        let h = self.history_height();
        let item = self.session.viewport.first_visible(
            self.session.transcript.items(),
            &self.session.live_rows,
            h,
        );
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
            Some(ItemKind::Tool {
                summarized: Some(full),
                ..
            }) => {
                if full.len() > CLIPBOARD_LIMIT {
                    return self.feedback("Item exceeds 64 KiB clipboard limit");
                }
                text.push_str(full);
            }
            Some(
                ItemKind::Peer { text: s, .. }
                | ItemKind::Operator(s)
                | ItemKind::Tool { preview: s, .. },
            ) => {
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
            self.session.copy = Some(text);
            self.feedback("Clipboard copy requested · History item");
        }
    }

    fn feedback(&mut self, msg: impl Into<String>) {
        self.session.search = Some(Search {
            feedback: Some(msg.into()),
            ..Search::default()
        });
    }

    pub(super) fn discard_search_paste(&mut self) -> bool {
        if let Some(log) = &mut self.session.log {
            return log.discard_search_paste();
        }
        if let Some(search) = &mut self.session.search {
            search.query_error = Some("Search unchanged · paste discarded");
            return true;
        }
        false
    }

    pub(super) fn paste_search(&mut self, text: &str) -> bool {
        if let Some(search) = self.session.search.as_mut() {
            search.insert(text);
            return true;
        }
        false
    }

    pub(super) fn update_search(&mut self) {
        let h = usize::from(self.ui.size.1.saturating_sub(self.viewer_header_rows()));
        let Some(search) = &mut self.session.search else {
            return;
        };
        if search.feedback.is_some() {
            return;
        }
        let items = self.session.transcript.items();
        let old = search.hit();
        let stamp = Committed {
            width: crate::display::content_width(self.ui.size.0),
            thinking: self.ui.thinking,
            artifacts: self.session.viewport.artifact_version(),
        };
        let reset = search.scanned != Some(stamp);
        // A live match sorts after full-text hits, its committed preview
        // before them. Use the source the viewport mapped at commit, even
        // if the commit arrived halfway through a resize scan.
        let viewport = &self.session.viewport;
        let mapped = viewport
            .anchor()
            .filter(|a| viewport.is_at_hit() && a.item().is_some());
        if !search.jump
            && search.restore.is_none()
            && let Some(hit) = old
            && (reset || (hit.item().is_none() && mapped.is_some()))
        {
            search.restore = Some((
                hit.anchor(),
                search.selected - search.item_hits(hit.anchor()).0,
            ));
        }
        if let Some((source @ Anchor::LiveTail { .. }, _)) = &mut search.restore
            && let Some(committed) = mapped
        {
            *source = committed;
        }
        if reset {
            search.next = 0;
            search.committed.clear();
            search.full = None;
            search.scanned = Some(stamp);
        }
        let next = &mut search.next;
        let scan = reset || *next < items.len();
        let live = self.session.live_rows.search_slices();
        let scan_live = search.live_dirty;
        if !scan
            && !scan_live
            && search.full.as_ref().is_none_or(|f| {
                matches!(f.page, Page::Failed)
                    || (f.finished() && f.cursor == self.session.transcript.rev())
            })
        {
            return;
        }
        let query = normalize(&search.query);
        if scan {
            self.session
                .viewport
                .set_history_geometry(stamp.width, stamp.thinking);
            if query.is_empty() {
                *next = items.len();
            }
            // Yield between layouts even on fast machines. Appends resume
            // at the first unseen item; only projection changes restart.
            let start = Instant::now();
            let end = (*next + 16).min(items.len());
            while *next < end {
                self.session
                    .viewport
                    .committed_hits(items, *next, &query, &mut search.committed);
                *next += 1;
                if start.elapsed() >= Duration::from_millis(3) {
                    break;
                }
            }
        }
        search.preview_pending = *next < items.len();
        if !search.preview_pending
            && !query.is_empty()
            && let Some(reader) = &mut self.session.history
        {
            let full = search.full.get_or_insert_with(|| Full {
                cursor: Seq(0),
                hits: Vec::new(),
                page: Page::Ready,
            });
            full.advance(
                reader,
                &query,
                self.session.transcript.rev(),
                items,
                &mut self.session.viewport,
                &search.committed,
            );
            if matches!(full.page, Page::Ready) {
                self.session.scheduler.immediate();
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
        if let Some((anchor, ordinal)) = search.restore {
            // Prefer a stable source anchor. Live rows have none, and wrapping
            // within a line can change the source offset of a committed row.
            let (start, group) = search.item_hits(anchor);
            let index = (!group.is_empty()).then(|| {
                let offset = group
                    .iter()
                    .position(|h| anchor.item().is_some() && h.anchor() == anchor)
                    .unwrap_or_else(|| ordinal.min(group.len() - 1));
                start + offset
            });
            if index.is_none() && search.full.as_ref().is_some_and(|f| !f.finished()) {
                return;
            }
            search.restore = None;
            search.selected =
                index.unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        } else if jump && (!search.committed.is_empty() || !search.live.is_empty()) {
            let nearest = self.session.viewport.nearest_hit(
                items,
                live.iter().map(|rows| rows.len()).sum(),
                h,
                &search.committed,
                &search.live,
            );
            // The viewport ranks rendered rows only. Detached matches sit
            // between committed previews and the live tail in Find's order.
            search.selected = if nearest < search.committed.len() {
                nearest
            } else {
                nearest + search.full_hits().len()
            };
        } else if jump {
            search.selected = 0;
        } else if search.hit() != old {
            search.selected = old
                .and_then(|hit| {
                    let (start, group) = search.item_hits(hit.anchor());
                    group.iter().position(|&h| h == hit).map(|i| start + i)
                })
                .unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        }
        if jump && (search.len() != 0 || search.full.as_ref().is_none_or(Full::finished)) {
            search.jump = false;
        }
        // A reflow rebuilds matches in batches. Apply buffered navigation
        // once, relative to the restored source rather than a partial list.
        let navigate = !search.jump && search.steps != 0;
        if navigate {
            let steps = std::mem::take(&mut search.steps);
            search.move_by(steps);
        }
        if jump || navigate || self.session.viewport.is_at_hit() {
            if let Some(hit) = search.hit() {
                self.session.viewport.jump(hit);
            } else if self.session.viewport.is_at_hit() {
                if matches!(
                    self.session.viewport.anchor(),
                    Some(crate::view::Anchor::LiveTail { .. })
                ) {
                    self.session.viewport.follow();
                }
                self.session.viewport.leave_hit();
            }
        }
    }

    pub(super) fn open_find(&mut self) {
        self.set_mode(super::Mode::Viewer);
        self.session.search = Some(Search {
            from_composer: true,
            ..Search::default()
        });
    }

    fn close_search(&mut self) {
        if let Some(search) = self.session.search.take() {
            self.session.viewport.leave_hit();
            if search.from_composer {
                self.set_mode(self.ui.previous);
            }
        }
    }

    pub(super) fn search_key(&mut self, key: Key) -> bool {
        if Shortcut::Find.matches(key) {
            if self.session.search.is_some() {
                self.close_search();
            } else {
                self.session.search = Some(Search::default());
            }
            return true;
        }
        let Some(search) = &mut self.session.search else {
            return false;
        };
        search.query_error = None;
        match key {
            key if Shortcut::Back.matches(key) => self.close_search(),
            Key::Backspace => {
                if super::keys::backspace(&mut search.query) {
                    search.query_changed();
                }
            }
            key if Shortcut::Clear.matches(key) => {
                search.query.clear();
                search.query_changed();
            }
            Key::Char(c) => search.insert(c.encode_utf8(&mut [0; 4])),
            key if let Some(by) = Shortcut::direction(key) => {
                if search.jump && search.scanned.is_none() {
                    self.update_search();
                }
                let Some(search) = &mut self.session.search else {
                    return true;
                };
                if search.jump || search.restore.is_some() {
                    search.steps += by;
                } else {
                    search.move_by(by);
                    if let Some(hit) = search.hit() {
                        self.session.viewport.jump(hit);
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
