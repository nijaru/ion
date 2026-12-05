mod live;
mod project;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use ion_core::{Item, ItemId};

pub use project::{LiveProjection, Projector};
pub(crate) use {live::LiveRows, project::Compact};

use project::Layout;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Anchor {
    Item { id: ItemId, source: usize },
    LiveTail { row: usize },
}

type LayoutKey = (ItemId, u16, bool);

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

    fn get(&mut self, item: &Item, (w, detail): (u16, bool)) -> Arc<Layout> {
        let key = (item.id, w, detail);
        self.tick += 1;
        if let Some((last, layout, _)) = self.layouts.get_mut(&key) {
            self.order.remove(last);
            *last = self.tick;
            self.order.insert(self.tick, key);
            return layout.clone();
        }
        let layout = Arc::new(Layout::new(item, w, detail));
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
}

#[derive(Default)]
pub struct Viewport {
    cache: Cache,
    anchor: Option<Anchor>,
    geometry: (u16, bool),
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
    }

    pub(crate) fn commit_live(&mut self, item: Option<&Item>, live: &LiveRows) {
        if let Some(Anchor::LiveTail { row }) = self.anchor {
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
        self.render(items, [&[], live, &[]], w, h, expanded)
    }

    pub(crate) fn render(
        &mut self,
        items: &[Item],
        live: [&[String]; 3],
        w: u16,
        h: usize,
        detail: bool,
    ) -> Vec<String> {
        self.geometry = (w, detail);
        let n = live.iter().map(|rows| rows.len()).sum();
        let Some((i, r)) = self.start(items, n).or_else(|| self.tail(items, n, h)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (j, item) in items[i..].iter().enumerate() {
            let layout = self.cache.get(item, self.geometry);
            let skip = if j == 0 { r } else { 0 };
            out.extend(layout.rows.iter().skip(skip).take(h - out.len()).cloned());
            if out.len() == h {
                return out;
            }
        }
        let skip = if i == items.len() { r } else { 0 };
        out.extend(
            live.into_iter()
                .flatten()
                .skip(skip)
                .take(h - out.len())
                .cloned(),
        );
        out
    }

    pub(crate) fn set_geometry(&mut self, w: u16, detail: bool) {
        self.geometry = (w, detail);
    }

    pub fn scroll(&mut self, items: &[Item], live: usize, h: usize, by: isize) {
        let Some(tail) = self.tail(items, live, h) else {
            return;
        };
        let start = self.start(items, live).unwrap_or(tail);
        let at = if by < 0 {
            self.move_up(items, start, by.unsigned_abs())
        } else if by > 0 {
            let (mut i, mut r) = (start.0, start.1.saturating_add(by.unsigned_abs()));
            while i < tail.0 {
                let n = self.cache.get(&items[i], self.geometry).rows.len();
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
        self.anchor = if at >= tail {
            None
        } else if let Some(item) = items.get(at.0) {
            let layout = self.cache.get(item, self.geometry);
            Some(Anchor::Item {
                id: item.id,
                source: layout.starts[at.1],
            })
        } else {
            Some(Anchor::LiveTail { row: at.1 })
        };
    }

    fn start(&mut self, items: &[Item], live: usize) -> Option<(usize, usize)> {
        match self.anchor? {
            Anchor::Item { id, source } => {
                let i = items.binary_search_by_key(&id, |item| item.id).ok()?;
                let layout = self.cache.get(&items[i], self.geometry);
                let r = layout
                    .starts
                    .partition_point(|&at| at <= source)
                    .saturating_sub(1);
                Some((i, r))
            }
            Anchor::LiveTail { row } => Some((items.len(), row.min(live.checked_sub(1)?))),
        }
    }

    fn tail(&mut self, items: &[Item], live: usize, h: usize) -> Option<(usize, usize)> {
        let (i, last) = if let Some(last) = live.checked_sub(1) {
            (items.len(), last)
        } else {
            let i = items.len().checked_sub(1)?;
            (i, self.cache.get(&items[i], self.geometry).rows.len() - 1)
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
            n -= r + 1;
            i -= 1;
            r = self.cache.get(&items[i], self.geometry).rows.len() - 1;
        }
        (i, r.saturating_sub(n))
    }
}
