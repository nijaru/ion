pub(crate) mod artifact;
mod live;
mod markdown;
mod navigation;
mod project;
mod row;
mod search;
pub(crate) use ion_tui::style;
mod tool;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use ion_session::{Item, ItemId, SessionId};

pub use project::{LiveProjection, Projector};
pub use tool::ToolDisplay;
pub(crate) use {
    live::LiveRows,
    project::{Compact, ItemGroup, item_group, last_group, tool_run},
    tool::{Detail, render_group},
};

use artifact::Artifacts;
use project::Layout;
pub(crate) use {
    row::{Row, Rows, flow},
    search::{Hit, live_hits, normalize},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Anchor {
    Item {
        id: ItemId,
        source: usize,
        sub_row: usize,
    },
    LiveTail {
        row: usize,
    },
}

type LayoutKey = (ItemId, u16, Detail, bool, bool, Option<ItemId>);

#[derive(Default)]
struct Cache {
    layouts: HashMap<LayoutKey, (u64, Arc<Layout>, usize)>,
    order: BTreeMap<u64, LayoutKey>,
    tick: u64,
    bytes: usize,
}

impl Cache {
    const CAP: usize = 512;
    const BYTES: usize = 2 * 1024 * 1024;

    fn get(&mut self, key: LayoutKey, build: impl FnOnce() -> Layout) -> Arc<Layout> {
        self.tick += 1;
        if let Some((last, layout, _)) = self.layouts.get_mut(&key) {
            self.order.remove(last);
            *last = self.tick;
            self.order.insert(self.tick, key);
            return layout.clone();
        }
        let layout = Arc::new(build());
        if layout.rows.is_empty() {
            return layout;
        }
        let bytes = layout.bytes();
        if bytes > Self::BYTES {
            return layout;
        }
        while self.layouts.len() >= Self::CAP || self.bytes + bytes > Self::BYTES {
            let Some((_, key)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, _, bytes)) = self.layouts.remove(&key) {
                self.bytes -= bytes;
            }
        }
        self.order.insert(self.tick, key);
        self.layouts.insert(key, (self.tick, layout.clone(), bytes));
        self.bytes += bytes;
        layout
    }
    fn invalidate(&mut self, id: ItemId) {
        self.layouts.retain(|key, (tick, _, bytes)| {
            if key.0 != id {
                return true;
            }
            self.order.remove(tick);
            self.bytes -= *bytes;
            false
        });
    }
}

#[derive(Default)]
pub struct Viewport {
    session: Option<SessionId>,
    cache: Cache,
    groups: HashMap<(ItemId, bool), Option<ItemGroup>>,
    artifact_version: u64,
    anchor: Option<Anchor>,
    live_origin: Option<(live::LiveOffset, usize)>,
    at_hit: bool,
    geometry: (u16, bool, bool),
    tool_display: ToolDisplay,
    pub(crate) artifacts: Artifacts,
}

impl Viewport {
    pub fn anchor(&self) -> Option<Anchor> {
        self.anchor
    }

    pub fn follow_tail(&self) -> bool {
        self.anchor.is_none()
    }

    pub fn follow(&mut self) {
        self.set_anchor(None);
    }

    fn set_anchor(&mut self, anchor: Option<Anchor>) {
        self.live_origin = None;
        self.anchor = anchor;
        self.leave_hit();
    }

    // Resolve the original source position on every reflow. Sampling the new
    // top row again would drift backwards by a partial line on each resize.
    pub(crate) fn reflow_live(
        &mut self,
        live: &mut LiveRows,
        update: impl FnOnce(&mut LiveRows) -> bool,
    ) -> bool {
        if !self.at_hit
            && let Some(Anchor::LiveTail { row }) = self.anchor
        {
            self.live_origin = self.live_origin.or_else(|| live.offset(row));
        }
        let changed = update(live);
        if changed
            && let Some((source, sub)) = self.live_origin
            && let Some(row) = live.row_at(source, sub)
        {
            self.anchor = Some(Anchor::LiveTail { row });
        }
        changed
    }

    pub(crate) fn commit_live(&mut self, item: Option<&Item>, live: &LiveRows) {
        if let Some(Anchor::LiveTail { row }) = self.anchor {
            // Keep search tracking active: the next scan replaces the provisional
            // hit with its committed match or the nearest surviving result.
            let origin = self.live_origin.take().or_else(|| live.offset(row));
            self.anchor = item.map(|item| {
                let (source, sub_row) = origin
                    .and_then(|(at, sub)| project::assistant_source(item, at).map(|s| (s, sub)))
                    .unwrap_or_default();
                Anchor::Item {
                    id: item.id,
                    source,
                    // The separator and the first content row can both start at byte zero.
                    sub_row: sub_row + usize::from(source == 0 && row > 0 && live.has_lead()),
                }
            });
        }
    }

    pub(crate) fn clear_live(&mut self) {
        if matches!(self.anchor, Some(Anchor::LiveTail { .. })) {
            self.follow();
        }
    }

    pub fn cache_len(&self) -> usize {
        self.cache.layouts.len()
    }

    pub fn cache_bytes(&self) -> usize {
        self.cache.bytes
    }

    fn scope(&mut self, session: &SessionId) {
        if self.session.as_ref() != Some(session) {
            self.session = Some(session.clone());
            self.cache = Cache::default();
            self.groups.clear();
            self.artifacts = Artifacts::default();
            self.artifact_version += 1;
            self.follow();
        }
    }

    pub fn rows(
        &mut self,
        session: &SessionId,
        items: &[Item],
        live: &[String],
        w: u16,
        h: usize,
        expanded: bool,
    ) -> Vec<String> {
        self.scope(session);
        let live: Vec<_> = live
            .iter()
            .map(|s| Row::plain(s, Default::default()))
            .collect();
        self.set_geometry(w, expanded, expanded, ToolDisplay::default());
        let mut rows = Vec::new();
        self.visit(items, [&[], &[], &live, &[], &[]], h, None, |row, _| {
            rows.push(row.text())
        });
        rows
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&mut self, items: &[Item], live: [&[Row]; 5], h: usize) -> Vec<Row> {
        let mut rows = Vec::new();
        self.visit(items, live, h, None, |row, _| rows.push(row.clone()));
        rows
    }

    pub(crate) fn visit(
        &mut self,
        items: &[Item],
        live: [&[Row]; 5],
        h: usize,
        hit: Option<Hit>,
        mut paint: impl FnMut(&Row, bool),
    ) {
        if h == 0 {
            return;
        }
        let n = live.iter().map(|rows| rows.len()).sum();
        let Some((i, r)) = self.start(items, n).or_else(|| self.tail(items, n, h)) else {
            return;
        };
        let mut left = h;
        for (j, item) in items.iter().enumerate().skip(i) {
            let layout = self.layout(items, j);
            if let Some(a) = self.detail(items, j).request(item) {
                self.artifacts.request(a);
            }
            let skip = if j == i { r } else { 0 };
            for (index, row) in layout.rows.iter().enumerate().skip(skip) {
                paint(row, hit.is_some_and(|m| m.marks(Some(item.id), index)));
                left -= 1;
                if left == 0 {
                    return;
                }
            }
        }
        let skip = if i == items.len() { r } else { 0 };
        for (index, row) in live::window(live, skip).take(left).enumerate() {
            paint(row, hit.is_some_and(|m| m.marks(None, skip + index)));
        }
    }

    pub(crate) fn set_geometry(
        &mut self,
        w: u16,
        detail: bool,
        thinking: bool,
        tools: ToolDisplay,
    ) {
        self.geometry = (w, detail, thinking);
        self.tool_display = tools;
    }

    fn group(&mut self, item: &Item) -> Option<ItemGroup> {
        let thinking = self.geometry.2;
        let key = (item.id, thinking);
        if let Some(&group) = self.groups.get(&key) {
            return group;
        }
        // Full-history search visits even invisible items. Don't retain a
        // second transcript-sized index for this layout optimization.
        if self.groups.len() >= 2 * Cache::CAP {
            self.groups.clear();
        }
        let group = item_group(item, thinking);
        self.groups.insert(key, group);
        group
    }

    fn detail(&mut self, items: &[Item], i: usize) -> Detail {
        let (_, expanded, _) = self.geometry;
        let diffs = self.tool_display.inline_diffs;
        if expanded {
            Detail::Expanded
        } else if self.tool_display.grouped && self.group(&items[i]) == Some(ItemGroup::Tool) {
            let prev = items[..i].iter().rev().find_map(|item| self.group(item));
            let next = items[i + 1..].iter().find_map(|item| self.group(item));
            if prev != Some(ItemGroup::Tool) && next != Some(ItemGroup::Tool) {
                Detail::Single { diffs }
            } else {
                Detail::Branch {
                    last: next != Some(ItemGroup::Tool),
                    diffs,
                }
            }
        } else {
            Detail::Inline(diffs)
        }
    }

    fn layout(&mut self, items: &[Item], i: usize) -> Arc<Layout> {
        let (w, _, thinking) = self.geometry;
        let item = &items[i];
        let Some(group) = self.group(item) else {
            return Arc::new(Layout::from_rows(Default::default()));
        };
        let prev = items[..i].iter().rev().find_map(|item| self.group(item));
        let lead_blank = group.lead_blank(prev);
        let detail = self.detail(items, i);
        // Only the first child owns a header that can change as more tools arrive.
        let head = matches!(detail, Detail::Branch { .. }) && prev != Some(ItemGroup::Tool);
        let tail = head.then(|| items[items.len() - 1].id);
        self.cache
            .get((item.id, w, detail, thinking, lead_blank, tail), || {
                if head {
                    let end = tool_run(items, i, thinking);
                    let run: Vec<_> = items[i..end]
                        .iter()
                        .filter(|item| matches!(item.kind, ion_session::ItemKind::Tool { .. }))
                        .collect();
                    let mut out = Rows::default();
                    tool::group_head(&mut out, &run, w, lead_blank);
                    out.append(tool::group_child(
                        item,
                        w,
                        detail,
                        &self.artifacts,
                        usize::MAX,
                    ));
                    Layout::from_rows(out)
                } else {
                    let req = detail.request(item);
                    let artifact = req
                        .as_ref()
                        .and_then(|r| self.artifacts.get(&r.artifact.id));
                    Layout::new(item, w, detail, thinking, lead_blank, artifact)
                }
            })
    }

    pub(crate) fn artifact_loaded(
        &mut self,
        id: ItemId,
        artifact: ion_session::ArtifactId,
        preview: Option<artifact::Preview>,
    ) {
        self.artifacts.insert(artifact, preview);
        self.cache.invalidate(id);
        self.artifact_version += 1;
    }

    pub fn scroll(
        &mut self,
        session: &SessionId,
        items: &[Item],
        live: usize,
        h: usize,
        by: isize,
    ) {
        self.scope(session);
        self.scroll_items(items, live, h, by);
    }

    pub(crate) fn scroll_items(&mut self, items: &[Item], live: usize, h: usize, by: isize) {
        let Some(tail) = self.tail(items, live, h) else {
            return;
        };
        let start = self.start(items, live).unwrap_or(tail);
        let at = if by < 0 {
            self.move_up(items, start, by.unsigned_abs())
        } else if by > 0 {
            let (mut i, mut r) = (start.0, start.1.saturating_add(by.unsigned_abs()));
            while i < tail.0 {
                let n = self.layout(items, i).rows.len();
                if r < n {
                    break;
                }
                r -= n;
                i += 1;
            }
            (i, r)
        } else {
            return;
        };
        self.position(items, at, tail);
    }

    fn start(&mut self, items: &[Item], live: usize) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        match anchor {
            Anchor::Item {
                id,
                source,
                sub_row,
            } => {
                let i = items.binary_search_by_key(&id, |item| item.id).ok()?;
                Some((i, self.layout(items, i).row_at(source, sub_row)))
            }
            Anchor::LiveTail { row } => Some((items.len(), row.min(live.checked_sub(1)?))),
        }
    }

    fn tail(&mut self, items: &[Item], live: usize, h: usize) -> Option<(usize, usize)> {
        let (i, last) = if let Some(last) = live.checked_sub(1) {
            (items.len(), last)
        } else {
            (0..items.len()).rev().find_map(|i| {
                self.layout(items, i)
                    .rows
                    .len()
                    .checked_sub(1)
                    .map(|last| (i, last))
            })?
        };
        Some(self.move_up(items, (i, last), h.saturating_sub(1)))
    }

    fn move_up(
        &mut self,
        items: &[Item],
        (mut i, mut r): (usize, usize),
        mut n: usize,
    ) -> (usize, usize) {
        while n > r && i != 0 {
            let Some((prev, last)) = (0..i).rev().find_map(|i| {
                self.layout(items, i)
                    .rows
                    .len()
                    .checked_sub(1)
                    .map(|last| (i, last))
            }) else {
                break;
            };
            n -= r + 1;
            (i, r) = (prev, last);
        }
        (i, r.saturating_sub(n))
    }
}

#[cfg(test)]
mod tests;
