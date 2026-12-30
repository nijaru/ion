pub(crate) mod artifact;
mod live;
mod markdown;
mod navigation;
mod project;
mod prompt;
mod row;
mod search;
pub(crate) use ion_tui::style;
mod tool;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use ion_session::{Item, ItemId, ItemKind, SessionId};

pub use project::{LiveProjection, Projector};
pub use tool::ToolDisplay;
pub(crate) use {
    live::{LiveGeometry, LiveRows, LiveWindow},
    project::{Compact, ItemGroup, has_reasoning, item_group, last_group, tool_batch},
    tool::{Detail, GroupRows, render_group},
};

use artifact::Artifacts;
use project::Projection;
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

pub(crate) fn header() -> Row {
    let mut row = Row::plain("ion", style::BRAND);
    row.push(concat!(" v", env!("CARGO_PKG_VERSION")), style::DIM);
    row
}

// Keep the resolved layout only for this traversal. Oversized items bypass
// the cache, so looking them up again to paint would wrap them twice.
struct Cursor {
    at: (usize, usize),
    layout: Option<Projection>,
}

type LayoutKey = (ItemId, u16, Detail, bool, bool, Option<ItemId>);

#[derive(Default)]
struct Cache {
    layouts: HashMap<LayoutKey, (u64, Projection, usize)>,
    order: BTreeMap<u64, LayoutKey>,
    tick: u64,
    bytes: usize,
}

impl Cache {
    const CAP: usize = 512;
    const BYTES: usize = 2 * 1024 * 1024;

    fn get(&mut self, key: LayoutKey, build: impl FnOnce() -> Projection) -> Projection {
        self.tick += 1;
        if let Some((last, layout, _)) = self.layouts.get_mut(&key) {
            self.order.remove(last);
            *last = self.tick;
            self.order.insert(self.tick, key);
            return layout.clone();
        }
        let layout = build();
        if layout.len() == 0 {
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

#[derive(Clone, Copy, Default)]
struct Position {
    anchor: Option<Anchor>,
    live_origin: Option<(live::LiveOffset, usize)>,
}

impl Position {
    // Repeatedly sampling wrapped rows would drift backwards on each resize.
    fn remember(&mut self, live: &LiveRows) {
        if let Some(Anchor::LiveTail { row }) = self.anchor {
            self.live_origin = self.live_origin.or_else(|| live.offset(row));
        }
    }

    fn reflow(&mut self, live: &LiveRows) {
        if let Some((source, sub)) = self.live_origin
            && let Some(row) = live.row_at(source, sub)
        {
            self.anchor = Some(Anchor::LiveTail { row });
        } else if let Some(Anchor::LiveTail { row }) = self.anchor {
            // A live removal can precede the journal result. Clamp the
            // display row without discarding the occurrence we are tracking.
            self.anchor = Some(Anchor::LiveTail {
                row: row.min(live.len().saturating_sub(1)),
            });
        }
    }

    fn commit_tool(&mut self, occ: ion_session::OccurrenceId, id: ItemId, live: &LiveRows) {
        self.remember(live);
        if let Some((live::LiveOffset::Tool(origin, source), sub_row)) = self.live_origin
            && origin == occ
        {
            self.anchor = Some(Anchor::Item {
                id,
                source,
                sub_row,
            });
            self.live_origin = None;
        }
    }

    fn commit_live(&mut self, item: Option<&Item>, live: &LiveRows) {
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
}

#[derive(Default)]
pub struct Viewport {
    session: Option<SessionId>,
    cache: Cache,
    groups: HashMap<ItemId, Option<ItemGroup>>,
    artifact_version: u64,
    position: Position,
    parked: Position,
    at_hit: bool,
    geometry: (u16, Option<Detail>, bool),
    tool_display: ToolDisplay,
    pub(crate) artifacts: Artifacts,
    pub(crate) open_batch: Option<tool::OpenBatch>,
    order: tool::BranchOrder,
}

impl Viewport {
    pub(crate) fn observe_batch(&mut self, transcript: &ion_session::Transcript) {
        let items = transcript.items();
        let Some(item) = items.last().filter(|_| transcript.has_pending_tools()) else {
            self.open_batch = None;
            return;
        };
        if let Some(batch) = &self.open_batch
            && (batch.seq == item.id.seq || batch.index(item).is_some())
        {
            return;
        }
        // Reports and nested publications break the run. Don't merge live
        // rows across them just because they, too, render as tools.
        self.open_batch = tool::OpenBatch::declared(item, items.len());
    }

    pub fn anchor(&self) -> Option<Anchor> {
        self.position.anchor
    }

    pub fn follow_tail(&self) -> bool {
        self.anchor().is_none()
    }

    pub fn follow(&mut self) {
        self.set_anchor(None);
    }

    pub(crate) fn set_anchor(&mut self, anchor: Option<Anchor>) {
        self.position = Position {
            anchor,
            live_origin: None,
        };
        self.leave_hit();
    }

    // History shares the layout and artifact caches, not navigation. Keep the
    // return position tracking the same source even if it commits offscreen.
    pub(crate) fn enter_history(&mut self) {
        self.parked = self.position;
    }

    pub(crate) fn leave_history(&mut self) {
        self.position = std::mem::take(&mut self.parked);
    }

    pub(crate) fn reflow_live(
        &mut self,
        live: &mut LiveRows,
        update: impl FnOnce(&mut LiveRows, Option<&tool::OpenBatch>) -> bool,
    ) -> bool {
        if !self.at_hit {
            self.position.remember(live);
        }
        self.parked.remember(live);
        let changed = update(live, self.open_batch.as_ref());
        if changed {
            self.position.reflow(live);
            self.parked.reflow(live);
        }
        changed
    }

    pub(crate) fn commit_tool(
        &mut self,
        occ: ion_session::OccurrenceId,
        id: ItemId,
        live: &LiveRows,
    ) {
        if !self.at_hit {
            self.position.commit_tool(occ, id, live);
        }
        self.parked.commit_tool(occ, id, live);
    }

    pub(crate) fn commit_live(&mut self, item: Option<&Item>, live: &LiveRows) {
        self.position.commit_live(item, live);
        self.parked.commit_live(item, live);
    }

    pub(crate) fn clear_live(&mut self) {
        if matches!(self.anchor(), Some(Anchor::LiveTail { .. })) {
            self.follow();
        }
        if matches!(self.parked.anchor, Some(Anchor::LiveTail { .. })) {
            self.parked = Position::default();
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
            self.order = tool::BranchOrder::default();
            self.artifacts = Artifacts::default();
            self.artifact_version += 1;
            self.parked = Position::default();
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
        self.visit(items, [live.as_slice()], h, None, |row, _| {
            rows.push(row.text())
        });
        rows
    }

    #[cfg(test)]
    pub(crate) fn snapshot<const N: usize>(
        &mut self,
        items: &[Item],
        live: [&[Row]; N],
        h: usize,
    ) -> Vec<Row> {
        let mut rows = Vec::new();
        self.visit(items, live, h, None, |row, _| rows.push(row.clone()));
        rows
    }

    // Borrow a contiguous suffix from compact publication. Once an item
    // leaves this window it must still be published in its original order.
    pub(crate) fn hold_inline(
        &mut self,
        items: &[Item],
        floor: usize,
        cap: usize,
        window: &mut LiveWindow,
    ) {
        let expanded = self.geometry.1.is_some();
        let items = &items[..window.batch_start.unwrap_or(items.len())];
        if floor >= items.len() && window.batch_start.is_some() {
            return;
        }
        if !expanded && !items[floor..].iter().rev().any(has_reasoning) {
            return;
        }
        let evidence = |item: &Item| {
            matches!(
                item.kind,
                ItemKind::Tool { .. } | ItemKind::Compaction { .. } | ItemKind::Handoff(_)
            )
        };
        // A separator, a label and at least one row of output.
        const EVIDENCE_ROWS: usize = 3;
        let latest = if expanded && window.batch_start.is_none() {
            // A detached preview appears below the newest prompt. Never
            // put an earlier task's result there, even while waiting for tools.
            items
                .iter()
                .rposition(|item| {
                    evidence(item) || matches!(item.kind, ItemKind::User(_) | ItemKind::Operator(_))
                })
                .filter(|&i| evidence(&items[i]))
        } else {
            None
        };
        let mut room = cap.saturating_sub(window.height);
        let mut held = Vec::new();
        for i in (floor..items.len()).rev() {
            if room == 0 {
                break;
            }
            let item = self.display_item(items, i);
            let mut layout = self.layout(items, i).tail(item, room);
            if expanded && evidence(&items[i]) {
                if room < EVIDENCE_ROWS && latest == Some(i) && layout.rows.len() > room {
                    break;
                }
                window.hold = Some(i);
                layout = Self::preview_tail(layout, room);
            }
            let len = layout.rows.len();
            let mut available = room;
            // Collapsed thoughts are mutable too. Once published, a resize
            // or alternate-screen visit can make their old rows unreachable.
            if has_reasoning(&items[i]) {
                if latest.is_some_and(|tool| tool < i) {
                    available = room.saturating_sub(EVIDENCE_ROWS);
                }
                // Never clip a permanent answer to make room for reasoning.
                if len > available {
                    let detail = self.detail(items, i);
                    let compact = self.single_layout(&items[i], detail, false, true);
                    if compact.len() > available {
                        break;
                    }
                }
                window.hold = Some(i);
            }
            let shown = len.min(available);
            held.push((i, layout, len - shown));
            room -= shown;
        }

        let mut start = window.hold.unwrap_or(items.len());
        // A compact group is one publication. Never split it at the first
        // visible expanded child, even if earlier children don't fit.
        if self.tool_display.grouped && items.get(start).is_some_and(project::batch_member) {
            while start > floor && project::batch_member(&items[start - 1]) {
                start -= 1;
            }
            window.hold = Some(start);
        }
        for (i, layout, skip) in held.into_iter().rev().filter(|(i, _, _)| *i >= start) {
            let item = self.display_item(items, i);
            if let Some(req) = self.detail(items, i).request(item) {
                window.requests.push(req);
            }
            window.height += layout.rows.len() - skip;
            window.held.push((layout, skip));
        }

        // A result can be entirely above the terminal after a long reply.
        // Show a detached preview without replaying the intervening answer.
        let limit = (cap - window.height).min(cap.div_ceil(2));
        if let Some(i) = latest
            && i < start
            && limit > 0
        {
            // Share space among recent siblings, leaving each a heading,
            // an omission marker and at least three rows of output.
            let mut first = i;
            if project::batch_member(&items[i]) {
                while first > 0
                    && i - first + 1 < limit / 5
                    && project::batch_member(&items[first - 1])
                {
                    first -= 1;
                }
            }
            // Look back one sibling, not through the entire batch. Keep
            // enough room for the latest heading, clipping cue and tail.
            let omitted = limit > EVIDENCE_ROWS
                && first > 0
                && project::batch_member(&items[first])
                && project::batch_member(&items[first - 1]);
            let mut remaining = limit - usize::from(omitted);
            let previews = (first..=i).map(|index| {
                let item = self.display_item(items, index);
                if let Some(req) = Detail::Preview.request(item) {
                    window.requests.push(req);
                }
                let layout = self
                    .single_layout(item, Detail::Preview, false, index > first)
                    .tail(item, remaining);
                let layout = Self::preview_tail(layout, remaining / (i - index + 1));
                remaining -= layout.rows.len();
                (layout, 0)
            });
            let hint = omitted.then(|| {
                let mut rows = Rows::default();
                rows.push(
                    Row::plain("… Earlier results hidden · F10 fullscreen", style::DIM),
                    0,
                );
                (Arc::new(rows), 0)
            });
            window.held.splice(..0, hint.into_iter().chain(previews));
            window.height += limit - remaining;
        }
    }

    fn preview_tail(layout: Arc<Rows>, limit: usize) -> Arc<Rows> {
        if layout.rows.len() <= limit {
            return layout;
        }
        let mut rows = Rows::default();
        // Keep the label even when the first row is a separator.
        let head = usize::from(layout.rows[0].spans.is_empty());
        rows.push(layout.rows[head].clone(), layout.starts[head]);
        let mut tail = layout.rows.len() + 1 - limit;
        // Count rendered rows, not source lines. A leading separator alone
        // doesn't mean any evidence was omitted.
        if limit >= 3 && tail > head + 1 {
            tail += 1;
            let hidden = tail - head - 1;
            rows.push(
                Row::plain(
                    format!("… {hidden} rows hidden · F10 fullscreen"),
                    style::DIM,
                ),
                layout.starts[head + 1],
            );
        }
        for i in tail..layout.rows.len() {
            rows.push(layout.rows[i].clone(), layout.starts[i]);
        }
        Arc::new(rows)
    }

    /// Scrolling to the last physical row must not switch back to a summary
    /// that omits it, even before the first tool result arrives.
    pub(crate) fn following_window(
        &mut self,
        items: &[Item],
        live: &LiveRows,
        cap: usize,
    ) -> Option<LiveWindow> {
        self.batch_window(items, live, cap).or_else(|| {
            (live.tool_height() > cap).then(|| live.window(cap, |_| Default::default()))
        })
    }

    /// Keep the mixed batch in one projection on both following surfaces.
    /// Search and scroll still address the original journal and live sources.
    pub(crate) fn batch_window(
        &mut self,
        items: &[Item],
        live: &LiveRows,
        cap: usize,
    ) -> Option<LiveWindow> {
        let seq = live.continued_batch()?;
        let start = self.open_batch.as_ref().filter(|b| b.seq == seq)?.start;
        let results = tool_batch(items, start);
        if start + results.len() != items.len() {
            return None;
        }
        let mut requests = Vec::new();
        let mut plan = live.window(cap, |room| {
            if self.geometry.1.is_none() {
                let lead = ItemGroup::Tool.lead_blank(last_group(&items[..start]), false);
                let diffs = self.tool_display.inline_diffs;
                let detail = Detail::Branch { last: false, diffs };
                requests.extend(
                    results
                        .iter()
                        .filter_map(|item| detail.request(item))
                        .take(32),
                );
                return render_group(
                    results,
                    self.geometry.0,
                    lead,
                    diffs,
                    &self.artifacts,
                    room,
                    self.open_batch.as_ref(),
                );
            }
            let mut group = GroupRows::default();
            // Reserve a title for each result before letting a long completed
            // preview consume the space for running children's progress.
            let count = room.min(results.len());
            let mut extra = room.saturating_sub(count + live.output_height());
            let mut children = Vec::new();
            for item in results.iter().rev().take(count) {
                let Some(idx) = self.open_batch.as_ref().and_then(|b| b.index(item)) else {
                    continue;
                };
                if let Some(req) = Detail::Expanded.request(item) {
                    requests.push(req);
                }
                let layout = self
                    .single_layout(item, Detail::Expanded, false, false)
                    .tail(item, 1 + extra);
                let layout = Self::preview_tail(layout, 1 + extra);
                extra -= layout.rows.len().saturating_sub(1);
                children.push((idx, layout));
            }
            children.sort_by_key(|(idx, _)| *idx);
            for (idx, layout) in children {
                group.child(idx, layout.rows.iter().cloned());
            }
            group
        });
        plan.batch_start = Some(start);
        plan.requests = requests;
        Some(plan)
    }

    pub(crate) fn visit<const N: usize>(
        &mut self,
        items: &[Item],
        live: [&[Row]; N],
        h: usize,
        hit: Option<Hit>,
        mut paint: impl FnMut(&Row, bool),
    ) {
        if h == 0 {
            return;
        }
        let n = live.iter().map(|rows| rows.len()).sum();
        let Some(Cursor {
            at: (i, r),
            layout: mut first,
        }) = self.start(items, n).or_else(|| self.tail(items, n, h))
        else {
            return;
        };
        let mut left = h;
        for j in i..items.len() {
            let item = self.display_item(items, j);
            let layout = first.take().unwrap_or_else(|| self.layout(items, j));
            if let Some(a) = self.detail(items, j).request(item) {
                self.artifacts.request(a);
            }
            let skip = if j == i { r } else { 0 };
            for (offset, row) in layout.rows(item, skip).enumerate() {
                paint(
                    &row,
                    hit.is_some_and(|m| m.marks(Some(item.id), skip + offset)),
                );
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
        self.geometry = (w, detail.then_some(Detail::Expanded), thinking);
        self.tool_display = tools;
    }

    pub(crate) fn set_history_geometry(&mut self, w: u16, thinking: bool) {
        self.geometry = (w, Some(Detail::History), thinking);
    }

    fn group(&mut self, item: &Item) -> Option<ItemGroup> {
        let key = item.id;
        if let Some(&group) = self.groups.get(&key) {
            return group;
        }
        // Full-history search visits even invisible items. Don't retain a
        // second transcript-sized index for this layout optimization.
        if self.groups.len() >= 2 * Cache::CAP {
            self.groups.clear();
        }
        let group = item_group(item);
        self.groups.insert(key, group);
        group
    }

    fn detail(&mut self, items: &[Item], i: usize) -> Detail {
        let diffs = self.tool_display.inline_diffs;
        if let Some(detail) = self.geometry.1 {
            detail
        } else if self.tool_display.grouped && self.group(&items[i]) == Some(ItemGroup::Tool) {
            let first = !i
                .checked_sub(1)
                .is_some_and(|j| project::batch_member(&items[j]));
            let last = !items.get(i + 1).is_some_and(project::batch_member)
                && !self
                    .open_batch
                    .as_ref()
                    .is_some_and(|batch| i >= batch.start);
            if first && last {
                Detail::Single { diffs }
            } else {
                Detail::Branch { last, diffs }
            }
        } else {
            Detail::Inline(diffs)
        }
    }

    // Traversal uses display slots. Anchors, artifacts and cache keys belong to
    // the result occupying the slot. History and search stay chronological.
    fn ordered(&self) -> bool {
        self.tool_display.grouped && self.geometry.1 != Some(Detail::History)
    }

    fn display_item<'a>(&mut self, items: &'a [Item], slot: usize) -> &'a Item {
        let source = if self.ordered() {
            self.order.source(items, slot)
        } else {
            slot
        };
        &items[source]
    }

    fn layout(&mut self, items: &[Item], i: usize) -> Projection {
        let (w, _, thinking) = self.geometry;
        let item = self.display_item(items, i);
        let Some(group) = self.group(item) else {
            return Projection::Ready(Arc::default());
        };
        let prev = items[..i].iter().rev().find_map(|item| self.group(item));
        let detail = self.detail(items, i);
        let lead_blank = group.lead_blank(prev, detail.expanded());
        let head = matches!(detail, Detail::Branch { .. })
            && (i == 0 || !project::batch_member(&items[i - 1]));
        if !head {
            return self.single_layout(item, detail, thinking, lead_blank);
        }
        let batch = tool_batch(items, i);
        // Later turns cannot change the header of a completed batch.
        let tail = batch.last().map(|item| item.id);
        self.cache
            .get((item.id, w, detail, thinking, lead_blank, tail), || {
                let mut out = Rows::default();
                let open = self.open_batch.as_ref().filter(|b| b.start == i);
                if lead_blank {
                    out.push(Row::default(), 0);
                }
                out.push(tool::group_head(batch, w, open), 0);
                out.append(tool::group_child(
                    item,
                    w,
                    detail,
                    &self.artifacts,
                    usize::MAX,
                ));
                Projection::Ready(Arc::new(out))
            })
    }

    fn single_layout(
        &mut self,
        item: &Item,
        detail: Detail,
        thinking: bool,
        lead_blank: bool,
    ) -> Projection {
        let w = self.geometry.0;
        // Prompts do not depend on disclosure, tool settings or reasoning.
        let (detail, thinking) = match item.kind {
            ItemKind::User(_) | ItemKind::Steer(_) | ItemKind::Operator(_) => {
                (Detail::Inline(false), false)
            }
            _ => (detail, thinking),
        };
        self.cache
            .get((item.id, w, detail, thinking, lead_blank, None), || {
                let req = detail.request(item);
                let artifact = req
                    .as_ref()
                    .and_then(|r| self.artifacts.get(&r.artifact.id));
                Projection::new(item, w, detail, thinking, lead_blank, artifact)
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
        let end = tail.at;
        let mut start = self.start(items, live).unwrap_or(tail);
        let at = if by < 0 {
            self.move_up(items, start, by.unsigned_abs()).at
        } else if by > 0 {
            let (mut i, mut r) = start.at;
            r = r.saturating_add(by.unsigned_abs());
            while i < end.0 {
                let n = start
                    .layout
                    .take()
                    .unwrap_or_else(|| self.layout(items, i))
                    .len();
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
        self.position(items, at, end);
    }

    fn start(&mut self, items: &[Item], live: usize) -> Option<Cursor> {
        let anchor = self.anchor()?;
        match anchor {
            Anchor::Item {
                id,
                source,
                sub_row,
            } => {
                let index = items.binary_search_by_key(&id, |item| item.id).ok()?;
                let i = if self.ordered() {
                    self.order.slot(items, index)?
                } else {
                    index
                };
                let layout = self.layout(items, i);
                Some(Cursor {
                    at: (i, layout.row_at(&items[index], source, sub_row)),
                    layout: Some(layout),
                })
            }
            Anchor::LiveTail { row } => Some(Cursor {
                at: (items.len(), row.min(live.checked_sub(1)?)),
                layout: None,
            }),
        }
    }

    fn previous(&mut self, items: &[Item], before: usize) -> Option<Cursor> {
        (0..before).rev().find_map(|i| {
            let layout = self.layout(items, i);
            let last = layout.len().checked_sub(1)?;
            Some(Cursor {
                at: (i, last),
                layout: Some(layout),
            })
        })
    }

    fn tail(&mut self, items: &[Item], live: usize, h: usize) -> Option<Cursor> {
        let last = match live.checked_sub(1) {
            Some(row) => Cursor {
                at: (items.len(), row),
                layout: None,
            },
            None => self.previous(items, items.len())?,
        };
        Some(self.move_up(items, last, h.saturating_sub(1)))
    }

    fn move_up(&mut self, items: &[Item], mut cursor: Cursor, mut n: usize) -> Cursor {
        while n > cursor.at.1 {
            let Some(prev) = self.previous(items, cursor.at.0) else {
                break;
            };
            n -= cursor.at.1 + 1;
            cursor = prev;
        }
        cursor.at.1 = cursor.at.1.saturating_sub(n);
        cursor
    }
}

#[cfg(test)]
mod tests;
