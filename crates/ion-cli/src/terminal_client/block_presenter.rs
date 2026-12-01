//! Disposable block layouts and source-relative reading over one conversation.
#[cfg(test)]
mod tests;
use std::collections::HashMap;

use ion_core::{TranscriptItem, TranscriptPart, TranscriptSource};
use ratatui::text::Line;

use super::conversation::{Conversation, DocumentId, Rows, Scope, Segment, SegmentIndex};
use crate::{
    presentation_style::Theme,
    tool_output::{OutputDetail, RenderOptions},
    transcript_render::ThinkingVisibility,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    Fact(TranscriptSource),
    Local(usize),
    Provisional(Option<TranscriptSource>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Anchor {
    key: Key,
    position: Option<crate::transcript_render::ReadingPoint>,
}

impl Anchor {
    fn row(&self, layout: &Layout, gap: bool) -> usize {
        // Hidden content projects to the block boundary until disclosed again.
        // Reprojection must not round the retained point to a fitted row start.
        self.position
            .and_then(|position| layout.content.locate(position))
            .map_or(0, |row| row + usize::from(gap))
    }
}

/// Reading retains a source point, not a row in a previous measurement. Layout
/// projection may move that point's row without rewriting the retained point.
#[derive(Default)]
pub(super) struct ConversationView {
    reading: bool,
    anchor: Option<Anchor>,
    last_top: Option<Anchor>,
    last_top_at_block_start: bool,
    highlight: Option<Anchor>,
    movement: isize,
    scope: Option<Scope>,
    at_start: bool,
    at_end: bool,
}

impl ConversationView {
    pub(super) fn scroll(&mut self, delta: isize) {
        if delta < 0 && !self.reading {
            self.reading = true;
            self.anchor = self.last_top;
        }
        if self.reading {
            self.movement = self.movement.saturating_add(delta);
        }
    }
    pub(super) fn follow_end(&mut self) {
        self.reading = false;
        self.anchor = None;
        self.last_top = None;
        self.highlight = None;
        self.movement = 0;
    }
    pub(super) fn start_at_top(&mut self) {
        self.reading = true;
        self.movement = isize::MIN + 1;
    }

    fn select_scope(&mut self, conversation: &Conversation) {
        if self.scope.as_ref() != conversation.scope() {
            self.follow_end();
            self.scope = conversation.scope().cloned();
        }
    }

    pub(super) fn land_at(&mut self, anchor: Anchor) {
        self.reading = true;
        self.anchor = Some(anchor);
        self.movement = 0;
    }

    pub(super) fn highlight(&mut self, hit: Option<Anchor>) {
        self.highlight = hit;
        if let Some(hit) = hit {
            self.land_at(hit);
        }
    }

    pub(super) fn top_source(&self) -> Option<TranscriptSource> {
        let anchor = self.highlight.or(self.last_top)?;
        if let Some(crate::transcript_render::ReadingPoint {
            root: crate::transcript_render::ContentRoot::Thinking(source),
            ..
        }) = anchor.position
        {
            return Some(source);
        }
        match anchor.key {
            Key::Fact(source) => Some(source),
            Key::Local(_) | Key::Provisional(_) => None,
        }
    }

    pub(super) fn top_activity(&self) -> Option<ion_core::TranscriptActivityIdentity> {
        match self.highlight.or(self.last_top)?.position?.root {
            crate::transcript_render::ContentRoot::Activity(identity) => Some(identity),
            _ => None,
        }
    }

    pub(super) fn at_start(&self) -> bool {
        self.at_start
    }

    pub(super) fn at_end(&self) -> bool {
        self.at_end
    }

    pub(super) fn is_reading(&self) -> bool {
        self.reading
    }
    pub(super) fn commit_response(
        &mut self,
        live: &ion_core::LiveTranscript,
        event: &ion_core::AgentEvent,
    ) {
        let Some(index) = live.provisional_item_index() else {
            return;
        };
        let after = live.projection().items[..index]
            .iter()
            .rev()
            .find_map(TranscriptItem::source);
        for anchor in [&mut self.anchor, &mut self.last_top].into_iter().flatten() {
            if anchor.key != Key::Provisional(after) {
                continue;
            }
            let part = match anchor.position {
                None => 0,
                Some(crate::transcript_render::ReadingPoint {
                    root: crate::transcript_render::ContentRoot::Part(part),
                    ..
                }) => part,
                _ => unreachable!("provisional assistant reading points belong to content parts"),
            };
            if let Some(source) = live.committed_part_source(event, part) {
                anchor.key = Key::Fact(source);
                if let Some(position) = &mut anchor.position {
                    position.root = crate::transcript_render::ContentRoot::Part(0);
                }
            }
        }
    }
    pub(super) fn discard_provisional(&mut self) {
        for anchor in [&mut self.anchor, &mut self.last_top] {
            if let Some(point) = anchor
                && let Key::Provisional(after) = point.key
            {
                *anchor = after.map(|source| Anchor {
                    key: Key::Fact(source),
                    position: None,
                });
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Format {
    cwd: std::path::PathBuf,
    theme: Theme,
    detail: OutputDetail,
    thinking: ThinkingVisibility,
}

struct Layout {
    revision: Option<u64>,
    content: crate::transcript_render::BlockLayout,
}

struct Block<'a> {
    key: Key,
    segment: Segment<'a>,
    gap: bool,
}

impl Block<'_> {
    fn project_anchor(&self, anchor: &Anchor) -> Option<Anchor> {
        if self.key == anchor.key {
            return Some(*anchor);
        }
        let Key::Fact(source) = anchor.key else {
            return None;
        };
        let Segment::Item(TranscriptItem::ActivityGroup(group)) = &self.segment else {
            return None;
        };
        if !group.thinking.iter().any(|note| note.source == source) {
            return None;
        }
        // A streamed note retains its committed fact coordinate. Resolve that
        // member into this block without rewriting the reader's source point.
        let position = anchor.position.map(|mut point| {
            assert_eq!(point.root, crate::transcript_render::ContentRoot::Part(0));
            point.root = crate::transcript_render::ContentRoot::Thinking(source);
            point
        });
        Some(Anchor {
            key: self.key,
            position,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Point {
    block: usize,
    row: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PlanKey {
    document: DocumentId,
    revision: u64,
    rows: Rows,
    thinking: bool,
}

struct Slot {
    key: Key,
    segment: SegmentIndex,
    gap: bool,
}

/// Ordered, width-independent coordinates for one document revision. The
/// conversation still owns every fact and notice; scroll never copies them.
struct WindowPlan {
    key: PlanKey,
    slots: Vec<Slot>,
    anchors: HashMap<Key, usize>,
    messages: Vec<usize>,
    live_start: LiveStart,
    running: Option<usize>,
}

enum LiveStart {
    Unknown,
    Known(Option<usize>),
}

impl WindowPlan {
    fn build(conversation: &Conversation, key: PlanKey) -> Self {
        let turn = conversation.live().and_then(|live| {
            live.projection()
                .items
                .iter()
                .find_map(super::transcript_item_turn)
        });
        let mut slots = Vec::new();
        let mut anchors = HashMap::new();
        let mut messages = Vec::new();
        let mut first_live = None;
        let mut running = None;
        visit_blocks(conversation, key.rows, key.thinking, |segment, block| {
            let index = slots.len();
            anchors.entry(block.key).or_insert(index);
            if let Segment::Item(item) = &block.segment {
                if matches!(item, TranscriptItem::User(_) | TranscriptItem::Assistant(_))
                    && block.segment.visible(key.thinking)
                {
                    messages.push(index);
                }
                if first_live.is_none()
                    && turn.is_some()
                    && super::transcript_item_turn(item) == turn
                {
                    first_live = Some(index);
                }
                if let TranscriptItem::ActivityGroup(group) = item {
                    for note in &group.thinking {
                        anchors.entry(Key::Fact(note.source)).or_insert(index);
                    }
                    if group
                        .activities
                        .iter()
                        .any(|activity| activity.state == ion_core::ActivityState::Running)
                    {
                        running = Some(index);
                    }
                }
            }
            slots.push(Slot {
                key: block.key,
                segment,
                gap: block.gap,
            });
        });
        Self {
            key,
            slots,
            anchors,
            messages,
            live_start: turn.map_or(LiveStart::Unknown, |_| LiveStart::Known(first_live)),
            running,
        }
    }

    fn block<'a>(&self, conversation: &'a Conversation, index: usize) -> Block<'a> {
        let slot = &self.slots[index];
        Block {
            key: slot.key,
            segment: conversation.segment(slot.segment),
            gap: slot.gap,
        }
    }

    fn has_layout_key(&self, key: Key) -> bool {
        // A reasoning source folded into an activity can still anchor reading,
        // but only the enclosing block owns a layout.
        self.anchors
            .get(&key)
            .is_some_and(|index| self.slots[*index].key == key)
    }

    fn clips_active_turn(&self, start: Point) -> bool {
        match self.live_start {
            LiveStart::Unknown => true,
            LiveStart::Known(first) => first.is_some_and(|index| {
                index < start.block
                    || (index == start.block && start.row > usize::from(self.slots[index].gap))
            }),
        }
    }
}

fn visit_blocks<'a>(
    conversation: &'a Conversation,
    rows: Rows,
    thinking: bool,
    mut visit: impl FnMut(SegmentIndex, Block<'a>),
) {
    let (mut previous, mut visible_before) = match rows {
        Rows::Mutable => conversation.before_mutable(thinking),
        Rows::Pending => (None, conversation.has_published_prefix()),
        Rows::All | Rows::Sealed => (None, false),
    };
    conversation.visit_segments(rows, |index| {
        let segment = conversation.segment(index);
        let key = match &segment {
            Segment::Item(item) => match item.source() {
                Some(source) => {
                    previous = Some(source);
                    Key::Fact(source)
                }
                None => Key::Provisional(previous),
            },
            Segment::Notice { ordinal, .. } => Key::Local(*ordinal),
        };
        let gap = visible_before;
        visible_before = gap || segment.visible(thinking);
        visit(index, Block { key, segment, gap });
    });
}

#[derive(Default)]
pub(super) struct BlockPresenter {
    plan: Option<WindowPlan>,
    layouts: LayoutCache,
}

#[derive(Default)]
struct LayoutCache {
    document: Option<DocumentId>,
    scope: Option<Scope>,
    format: Option<Format>,
    width: Option<usize>,
    entries: HashMap<(Key, usize), Layout>,
}

impl LayoutCache {
    fn configure(
        &mut self,
        conversation: &Conversation,
        width: usize,
        options: &RenderOptions<'_>,
    ) {
        if self.document != Some(conversation.id())
            || self.scope.as_ref() != conversation.scope()
            || self.format.as_ref().is_none_or(|format| {
                format.cwd != options.cwd
                    || format.theme != *options.theme
                    || format.detail != options.detail
                    || format.thinking != options.thinking
            })
        {
            self.entries.clear();
            self.document = Some(conversation.id());
            self.scope = conversation.scope().cloned();
            self.format = Some(Format {
                cwd: options.cwd.to_owned(),
                theme: options.theme.clone(),
                detail: options.detail,
                thinking: options.thinking,
            });
        }
        if self.width != Some(width) {
            self.entries
                .retain(|(_, measured_width), _| measured_width.abs_diff(width) <= 1);
            self.width = Some(width);
        }
    }

    fn retain_plan(&mut self, plan: &WindowPlan) {
        self.entries.retain(|(key, _), _| plan.has_layout_key(*key));
        if plan.key.rows == Rows::Mutable
            && self.entries.capacity() > self.entries.len().saturating_add(16).saturating_mul(4)
        {
            // Inline follow transfers the settled prefix to the terminal.
            // Release the old browsing table as well as its archived layouts.
            self.entries.shrink_to_fit();
        }
    }

    fn layout_segment(
        segment: &Segment<'_>,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> crate::transcript_render::BlockLayout {
        match segment {
            Segment::Item(item) => crate::transcript_render::layout(item, width, options),
            Segment::Notice { text, .. } => {
                crate::transcript_render::BlockLayout::literal(text, width)
            }
        }
    }

    fn layout(
        &mut self,
        block: &Block<'_>,
        revision: u64,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> &Layout {
        let version = match &block.segment {
            Segment::Item(item) if !item.is_sealed() => Some(revision),
            _ => None,
        };
        if self
            .entries
            .get(&(block.key, width))
            .is_none_or(|layout| layout.revision != version)
        {
            let content = Self::layout_segment(&block.segment, width, options);
            self.entries.insert(
                (block.key, width),
                Layout {
                    revision: version,
                    content,
                },
            );
        }
        &self.entries[&(block.key, width)]
    }

    fn height(
        &mut self,
        block: &Block<'_>,
        revision: u64,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> usize {
        let rows = self
            .layout(block, revision, width, options)
            .content
            .rows
            .len();
        rows + usize::from(rows > 0 && block.gap)
    }

    fn shift(
        &mut self,
        plan: &WindowPlan,
        conversation: &Conversation,
        mut point: Point,
        mut delta: isize,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> Point {
        let revision = plan.key.revision;
        while delta < 0 {
            if point.row == 0 {
                if point.block == 0 {
                    break;
                }
                point.block -= 1;
                let block = plan.block(conversation, point.block);
                point.row = self.height(&block, revision, width, options);
            }
            let take = point.row.min(delta.unsigned_abs());
            point.row -= take;
            delta += take as isize;
        }
        while delta > 0 && point.block < plan.slots.len() {
            let block = plan.block(conversation, point.block);
            let remaining = self.height(&block, revision, width, options) - point.row;
            let take = remaining.min(delta as usize);
            point.row += take;
            delta -= take as isize;
            if take == remaining {
                point.block += 1;
                point.row = 0;
            }
        }
        point
    }

    fn focused(
        &mut self,
        plan: &WindowPlan,
        conversation: &Conversation,
        budget: usize,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        if budget == 0 {
            return vec![];
        }
        let revision = plan.key.revision;
        let items = conversation.mutable_items();
        let mut rows =
            crate::transcript_render::activity::context_summary(items, width, options.theme);
        if rows.is_empty() {
            rows.push(Line::styled(
                crate::display_text::fit_line("… earlier conversation · /tool all", width),
                options
                    .theme
                    .style(crate::presentation_style::Role::Secondary),
            ));
        }
        rows.truncate(budget.saturating_sub(2).clamp(1, 3));
        let attention = crate::transcript_render::activity::attention(items, width, options);
        if let Some(attention) = &attention
            && rows.len() < budget
        {
            rows.push(attention.row.clone());
        }
        let remaining = budget.saturating_sub(rows.len());
        let block = plan
            .running
            .map(|index| plan.block(conversation, index))
            .or_else(|| {
                (0..plan.slots.len())
                    .rev()
                    .map(|index| plan.block(conversation, index))
                    .find(|block| {
                        !self
                            .layout(block, revision, width, options)
                            .content
                            .rows
                            .is_empty()
                    })
            });
        let Some(block) = block else { return rows };
        let layout = self.layout(&block, revision, width, options);
        if let Segment::Item(TranscriptItem::ActivityGroup(group)) = block.segment {
            let mut selected: Vec<_> = layout
                .content
                .activities
                .iter()
                .filter(|item| {
                    attention.as_ref().is_none_or(|pin| {
                        pin.source != group.source
                            || pin.nested
                            || !item.source.contains(&pin.activity)
                    })
                })
                .collect();
            if remaining == 0 || selected.is_empty() {
                return rows;
            }
            let capacity = remaining - 1;
            let omitted_row = usize::from(selected.len() > capacity && capacity > 1);
            selected.sort_by_key(|item| (item.priority, std::cmp::Reverse(item.row)));
            selected.truncate(capacity.saturating_sub(omitted_row));
            selected.sort_by_key(|item| item.row);
            rows.push(Line::styled(
                crate::display_text::fit_line("• Current activity", width),
                options
                    .theme
                    .style(crate::presentation_style::Role::Heading),
            ));
            for (position, item) in selected.iter().enumerate() {
                let last = position + 1 == selected.len() && omitted_row == 0;
                let mut row = layout.content.rows[item.row].clone();
                let branch = if last { "└ " } else { "├ " };
                if let Some(first) = row.spans.first_mut() {
                    let rest = ["├ ", "└ ", "• "]
                        .iter()
                        .find_map(|prefix| first.content.strip_prefix(prefix));
                    if let Some(rest) = rest {
                        first.content = format!("{branch}{rest}").into();
                    } else {
                        row.spans.insert(0, ratatui::text::Span::raw(branch));
                    }
                }
                rows.push(row);
            }
            if omitted_row > 0 {
                let shown: usize = selected.iter().map(|item| item.source.len()).sum();
                let pinned = usize::from(
                    attention
                        .as_ref()
                        .is_some_and(|pin| pin.source == group.source && !pin.nested),
                );
                rows.push(Line::styled(
                    crate::display_text::fit_line(
                        &format!(
                            "└ {} more · /tools",
                            group.activities.len() - shown - pinned
                        ),
                        width,
                    ),
                    options
                        .theme
                        .style(crate::presentation_style::Role::Secondary),
                ));
            }
        } else if remaining > 0 {
            let omitted = layout.content.rows.len().saturating_sub(remaining);
            let mut body = layout.content.rows[omitted..].to_vec();
            if omitted > 0
                && let Some(first) = body.first_mut()
            {
                let prefix = match block.segment {
                    Segment::Item(TranscriptItem::User(message)) if message.steering => "↳ … ",
                    Segment::Item(TranscriptItem::Assistant(message))
                        if message
                            .parts
                            .iter()
                            .all(|part| matches!(part, TranscriptPart::Thinking(_))) =>
                    {
                        "Thinking · … "
                    }
                    _ => "… ",
                };
                first.spans.insert(0, ratatui::text::Span::raw(prefix));
                if first.width() > width {
                    let mut wrapped = vec![];
                    crate::display_text::push_styled(
                        &mut wrapped,
                        "",
                        "",
                        std::mem::take(first),
                        width.saturating_sub(1).max(1),
                    );
                    *first = wrapped
                        .into_iter()
                        .next()
                        .expect("a retained row has a display line");
                    if width > 1 {
                        first.spans.push(ratatui::text::Span::raw("…"));
                    }
                }
            }
            rows.extend(body);
        }
        rows
    }
}

impl BlockPresenter {
    pub(super) fn publication(
        &mut self,
        conversation: &Conversation,
        width: usize,
        selection: Rows,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        self.layouts.configure(conversation, width, options);
        let mut rows = Vec::new();
        visit_blocks(
            conversation,
            selection,
            options.thinking != ThinkingVisibility::Hidden,
            |_, block| {
                // Transferring native scrollback does not prime the viewport cache.
                let body = LayoutCache::layout_segment(&block.segment, width, options).rows;
                if !body.is_empty() {
                    if block.gap {
                        rows.push(Line::default());
                    }
                    rows.extend(body);
                }
            },
        );
        rows
    }

    fn plan(&mut self, conversation: &Conversation, rows: Rows, thinking: bool) {
        let key = PlanKey {
            document: conversation.id(),
            revision: conversation.revision(),
            rows,
            thinking,
        };
        if self.plan.as_ref().is_none_or(|plan| plan.key != key) {
            let plan = WindowPlan::build(conversation, key);
            self.layouts.retain_plan(&plan);
            self.plan = Some(plan);
        }
    }

    pub(super) fn jump_message(
        &mut self,
        conversation: &Conversation,
        view: &mut ConversationView,
        forward: bool,
        thinking: ThinkingVisibility,
    ) {
        view.select_scope(conversation);
        self.plan(
            conversation,
            Rows::All,
            thinking == ThinkingVisibility::Visible,
        );
        let plan = self.plan.as_ref().expect("planned transcript");
        let current = view.anchor.or(view.last_top);
        let index = current
            .and_then(|anchor| plan.anchors.get(&anchor.key).copied())
            .unwrap_or(plan.slots.len());
        let at_start = current.is_some_and(|anchor| {
            anchor.position.is_none()
                || (view.last_top_at_block_start
                    && view.last_top.is_some_and(|top| {
                        top.key == anchor.key && top.position == anchor.position
                    }))
        });
        let next = if forward {
            plan.messages
                .get(plan.messages.partition_point(|slot| *slot <= index))
        } else {
            plan.messages[..plan
                .messages
                .partition_point(|slot| *slot < index || (*slot == index && !at_start))]
                .last()
        };
        if let Some(&next) = next {
            view.land_at(Anchor {
                key: plan.slots[next].key,
                position: None,
            });
        }
    }

    pub(super) fn find(
        conversation: &Conversation,
        width: usize,
        options: &RenderOptions<'_>,
        query: &str,
        limit: usize,
    ) -> Vec<Anchor> {
        // The caller owns one bounded committed page. Local notices and a
        // provisional assistant response are not part of that search scope.
        let folded = query
            .chars()
            .flat_map(char::to_lowercase)
            .collect::<String>();
        let mut hits = Vec::new();
        for item in conversation.items() {
            let Some(source) = item.source() else {
                continue;
            };
            let points =
                crate::transcript_render::find(item, width, options, &folded, limit - hits.len());
            hits.extend(points.into_iter().map(|position| Anchor {
                key: Key::Fact(source),
                position: Some(position),
            }));
            if hits.len() == limit {
                break;
            }
        }
        hits
    }

    pub(super) fn window(
        &mut self,
        conversation: &Conversation,
        view: &mut ConversationView,
        (width, budget): (usize, usize),
        inline: bool,
        active: bool,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        self.layouts.configure(conversation, width, options);
        view.select_scope(conversation);
        let rows = if inline && !view.reading {
            Rows::Mutable
        } else {
            Rows::All
        };
        self.plan(
            conversation,
            rows,
            options.thinking == ThinkingVisibility::Visible,
        );
        let plan = self
            .plan
            .as_ref()
            .expect("the viewport planned this document revision");
        let revision = plan.key.revision;
        let tail = Point {
            block: plan.slots.len(),
            row: 0,
        };
        let back = isize::try_from(budget).expect("terminal row budget fits isize");
        let mut project = |anchor: Anchor| {
            let &index = plan.anchors.get(&anchor.key)?;
            let block = plan.block(conversation, index);
            let point = block.project_anchor(&anchor)?;
            let layout = self.layouts.layout(&block, revision, width, options);
            Some(Point {
                block: index,
                row: point.row(layout, block.gap),
            })
        };
        let highlighted = view.highlight.and_then(&mut project);
        let mut start = view
            .anchor
            .filter(|_| view.reading)
            .and_then(project)
            .unwrap_or_else(|| {
                self.layouts
                    .shift(plan, conversation, tail, -back, width, options)
            });
        let movement = std::mem::take(&mut view.movement);
        start = self
            .layouts
            .shift(plan, conversation, start, movement, width, options);
        if view.reading && movement > 0 && start.block == plan.slots.len() {
            view.follow_end();
            return self.window(conversation, view, (width, budget), inline, active, options);
        }
        let mut rows = Vec::new();
        let mut first = None;
        let mut point = start;
        while point.block < plan.slots.len() && rows.len() < budget {
            let block = plan.block(conversation, point.block);
            let layout = self.layouts.layout(&block, revision, width, options);
            let body = &layout.content.rows;
            let gap = usize::from(!body.is_empty() && block.gap);
            if point.row >= body.len() + gap {
                point.block += 1;
                point.row = 0;
                continue;
            }
            if first.is_none() {
                view.last_top_at_block_start = point.row <= gap;
            }
            first.get_or_insert(Anchor {
                key: block.key,
                position: if gap > 0 && point.row == 0 {
                    None
                } else {
                    Some(layout.content.reading_point(point.row - gap))
                },
            });
            if gap > 0 && point.row == 0 {
                rows.push(Line::default());
            } else {
                let mut row = body[point.row - gap].clone();
                if highlighted == Some(point) {
                    row = row.style(
                        ratatui::style::Style::default()
                            .add_modifier(ratatui::style::Modifier::REVERSED),
                    );
                }
                rows.push(row);
            }
            point.row += 1;
        }
        view.at_start = start.block == 0 && start.row == 0;
        // If the last fitted row ends a block, trailing hidden reasoning
        // is not another scroll step. Use the visible end for page crossing.
        while point.block < plan.slots.len()
            && point.row
                == self.layouts.height(
                    &plan.block(conversation, point.block),
                    revision,
                    width,
                    options,
                )
        {
            point.block += 1;
            point.row = 0;
        }
        view.at_end = point.block == plan.slots.len();
        view.last_top = first;
        if view.reading && (movement != 0 || view.anchor.is_none()) {
            view.anchor = first;
        }
        // Old fullscreen history can be clipped without losing the live turn.
        // Do not walk the settled prefix to decide whether to focus activity.
        if active
            && !view.reading
            && (start.block > 0 || start.row > 0)
            && (inline || plan.clips_active_turn(start))
        {
            return self
                .layouts
                .focused(plan, conversation, budget, width, options);
        }
        rows
    }
}
