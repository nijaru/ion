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

use ion_core::{Item, ItemId};

pub use project::{LiveProjection, Projector};
pub(crate) use {live::LiveRows, project::Compact};

use artifact::{Artifacts, Request};
use project::Layout;
pub(crate) use {row::Row, search::Hit};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Anchor {
    Item { id: ItemId, source: usize },
    LiveTail { row: usize },
}

type LayoutKey = (ItemId, u16, bool, bool, bool);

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
        (w, detail, thinking): (u16, bool, bool),
        first: bool,
        artifacts: &Artifacts,
    ) -> Arc<Layout> {
        let key = (item.id, w, detail, thinking, first);
        self.tick += 1;
        if let Some((last, layout, _)) = self.layouts.get_mut(&key) {
            self.order.remove(last);
            *last = self.tick;
            self.order.insert(self.tick, key);
            return layout.clone();
        }
        let req = Request::for_item(item);
        let artifact = req.as_ref().and_then(|r| artifacts.get(&r.artifact.id));
        let layout = Arc::new(Layout::new(item, w, detail, thinking, first, artifact));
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
    cache: Cache,
    anchor: Option<Anchor>,
    jump: Option<Hit>,
    geometry: (u16, bool, bool),
    first: Option<ItemId>,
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
            self.anchor = item.map(|item| Anchor::Item {
                id: item.id,
                source: live
                    .offset(row)
                    .and_then(|at| project::assistant_source(item, at))
                    .unwrap_or(0),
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

    pub fn rows(
        &mut self,
        items: &[Item],
        live: &[String],
        w: u16,
        h: usize,
        expanded: bool,
    ) -> Vec<String> {
        let live: Vec<_> = live
            .iter()
            .map(|s| Row::plain(s, Default::default()))
            .collect();
        self.set_geometry(w, expanded, expanded);
        self.render(items, [&[], &live], h, None)
            .iter()
            .map(Row::text)
            .collect()
    }

    pub(crate) fn render(
        &mut self,
        items: &[Item],
        live: [&[Row]; 2],
        h: usize,
        hit: Option<Hit>,
    ) -> Vec<Row> {
        if h == 0 {
            return Vec::new();
        }
        self.first = items.first().map(|item| item.id);
        let n = live.iter().map(|rows| rows.len()).sum();
        let Some((i, r)) = self.start(items, n).or_else(|| self.tail(items, n, h)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (j, item) in items[i..].iter().enumerate() {
            let layout = self.layout(item);
            if let Some(a) = Request::for_item(item) {
                self.artifacts.request(a);
            }
            let skip = if j == 0 { r } else { 0 };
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

    pub(crate) fn set_geometry(&mut self, w: u16, detail: bool, thinking: bool) {
        self.geometry = (w, detail, thinking);
    }

    fn layout(&mut self, item: &Item) -> Arc<Layout> {
        self.cache.get(
            item,
            self.geometry,
            self.first == Some(item.id),
            &self.artifacts,
        )
    }

    pub(crate) fn artifact_loaded(
        &mut self,
        id: ItemId,
        artifact: ion_core::ArtifactId,
        preview: Option<artifact::Preview>,
    ) {
        self.artifacts.insert(artifact, preview);
        self.cache.invalidate(id);
    }

    pub fn scroll(&mut self, items: &[Item], live: usize, h: usize, by: isize) {
        self.first = items.first().map(|item| item.id);
        let Some(tail) = self.tail(items, live, h) else {
            return;
        };
        let start = self.start(items, live).unwrap_or(tail);
        let at = if by < 0 {
            self.move_up(items, start, by.unsigned_abs())
        } else if by > 0 {
            let (mut i, mut r) = (start.0, start.1.saturating_add(by.unsigned_abs()));
            while i < tail.0 {
                let n = self.layout(&items[i]).rows.len();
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
            let layout = self.layout(item);
            layout.starts.get(at.1).map(|&source| Anchor::Item {
                id: item.id,
                source,
            })
        } else {
            Some(Anchor::LiveTail { row: at.1 })
        };
    }

    fn start(&mut self, items: &[Item], live: usize) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        match anchor {
            Anchor::Item { id, source } => {
                let i = items.binary_search_by_key(&id, |item| item.id).ok()?;
                let layout = self.layout(&items[i]);
                let r = self
                    .jump
                    .and_then(|hit| hit.exact_row(anchor, &layout.starts))
                    .unwrap_or_else(|| {
                        layout
                            .starts
                            .partition_point(|&at| at <= source)
                            .saturating_sub(1)
                    });
                Some((i, r))
            }
            Anchor::LiveTail { row } => Some((items.len(), row.min(live.checked_sub(1)?))),
        }
    }

    fn tail(&mut self, items: &[Item], live: usize, h: usize) -> Option<(usize, usize)> {
        let (i, last) = if let Some(last) = live.checked_sub(1) {
            (items.len(), last)
        } else {
            items.iter().enumerate().rev().find_map(|(i, item)| {
                self.layout(item)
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
            let Some((prev, last)) = items[..i].iter().enumerate().rev().find_map(|(i, item)| {
                self.layout(item)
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
