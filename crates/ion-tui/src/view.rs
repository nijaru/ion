pub(crate) mod artifact;
mod live;
mod markdown;
mod project;
mod row;
mod search;
pub(crate) mod style;
mod tool;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use ion_core::{Item, ItemId, SessionId};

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
    row::{Row, Rows},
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

type LayoutKey = (ItemId, u16, Detail, bool, bool);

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

    fn get(
        &mut self,
        item: &Item,
        (w, detail, thinking): (u16, Detail, bool),
        lead_blank: bool,
        artifacts: &Artifacts,
    ) -> Arc<Layout> {
        let key = (item.id, w, detail, thinking, lead_blank);
        self.tick += 1;
        if let Some((last, layout, _)) = self.layouts.get_mut(&key) {
            self.order.remove(last);
            *last = self.tick;
            self.order.insert(self.tick, key);
            return layout.clone();
        }
        let req = detail.request(item);
        let artifact = req.as_ref().and_then(|r| artifacts.get(&r.artifact.id));
        let layout = Arc::new(Layout::new(item, w, detail, thinking, lead_blank, artifact));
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
        self.anchor = None;
        self.leave_hit();
    }

    pub(crate) fn commit_live(&mut self, item: Option<&Item>, live: &LiveRows) {
        if let Some(Anchor::LiveTail { row }) = self.anchor {
            self.leave_hit();
            self.anchor = item.map(|item| {
                let (source, sub_row) = live
                    .offset(row)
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
        self.render(items, [&[], &[], &live, &[], &[]], h, None)
            .iter()
            .map(Row::text)
            .collect()
    }

    pub(crate) fn render(
        &mut self,
        items: &[Item],
        live: [&[Row]; 5],
        h: usize,
        hit: Option<Hit>,
    ) -> Vec<Row> {
        if h == 0 {
            return Vec::new();
        }
        let n = live.iter().map(|rows| rows.len()).sum();
        let Some((i, r)) = self.start(items, n).or_else(|| self.tail(items, n, h)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (j, item) in items.iter().enumerate().skip(i) {
            let layout = self.layout(items, j);
            if let Some(a) = self.detail(items, j).request(item) {
                self.artifacts.request(a);
            }
            let skip = if j == i { r } else { 0 };
            out.extend(
                layout
                    .rows
                    .iter()
                    .enumerate()
                    .skip(skip)
                    .take(h - out.len())
                    .map(|(i, row)| marked(row, hit.is_some_and(|m| m.marks(Some(item.id), i)))),
            );
            if out.len() == h {
                return out;
            }
        }
        let skip = if i == items.len() { r } else { 0 };
        out.extend(
            live.into_iter()
                .flatten()
                .enumerate()
                .skip(skip)
                .take(h - out.len())
                .map(|(i, row)| marked(row, hit.is_some_and(|m| m.marks(None, i)))),
        );
        out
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
        *self
            .groups
            .entry((item.id, thinking))
            .or_insert_with(|| item_group(item, thinking))
    }

    fn detail(&mut self, items: &[Item], i: usize) -> Detail {
        let (_, expanded, _) = self.geometry;
        let diffs = self.tool_display.inline_diffs;
        if expanded {
            Detail::Expanded
        } else if self.tool_display.grouped
            && matches!(items[i].kind, ion_core::ItemKind::Tool { .. })
        {
            let next = items[i + 1..].iter().find_map(|item| self.group(item));
            Detail::Branch {
                last: next != Some(ItemGroup::Tool),
                diffs,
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
        if matches!(detail, Detail::Branch { .. }) {
            // Keep each child under its own item ID even when the group grows or expands.
            let mut out = row::Rows::default();
            if prev != Some(ItemGroup::Tool) {
                let run: Vec<_> = items[i..]
                    .iter()
                    .map_while(|item| match self.group(item) {
                        Some(ItemGroup::Tool) => Some(Some(item)),
                        None => Some(None),
                        _ => None,
                    })
                    .flatten()
                    .collect();
                tool::group_head(&mut out, &run, w, lead_blank);
            }
            out.append(tool::group_child(item, w, detail, &self.artifacts));
            Arc::new(Layout::from_rows(out))
        } else {
            self.cache
                .get(item, (w, detail, thinking), lead_blank, &self.artifacts)
        }
    }

    pub(crate) fn artifact_loaded(
        &mut self,
        id: ItemId,
        artifact: ion_core::ArtifactId,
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
        self.leave_hit();
        self.anchor = if at >= tail {
            None
        } else if let Some(item) = items.get(at.0) {
            self.layout(items, at.0).anchor(item.id, at.1)
        } else {
            Some(Anchor::LiveTail { row: at.1 })
        };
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

fn marked(row: &Row, highlight: bool) -> Row {
    let mut row = row.clone();
    if highlight {
        for span in &mut row.spans {
            span.style.reverse = true;
        }
    }
    row
}

#[cfg(test)]
mod tests;
