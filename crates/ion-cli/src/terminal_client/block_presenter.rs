//! Disposable block layouts and source-relative reading over one conversation.
#[cfg(test)]
mod tests;
use std::collections::{HashMap, HashSet};

use ion_core::{TranscriptItem, TranscriptPart, TranscriptSource};
use ratatui::text::Line;

use super::conversation::{Conversation, Rows, Scope, Segment};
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

#[derive(Clone, Copy)]
struct Anchor {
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
        self.movement = 0;
    }
    pub(super) fn start_at_top(&mut self) {
        self.reading = true;
        self.movement = isize::MIN + 1;
    }

    pub(super) fn top_source(&self) -> Option<TranscriptSource> {
        match self.last_top?.key {
            Key::Fact(source) => Some(source),
            Key::Local(_) | Key::Provisional(_) => None,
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
    details_hint: String,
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

#[derive(Clone, Copy)]
struct Point {
    block: usize,
    row: usize,
}

#[derive(Default)]
pub(super) struct BlockPresenter {
    scope: Option<Scope>,
    format: Option<Format>,
    layouts: HashMap<(Key, usize), Layout>,
}

impl BlockPresenter {
    fn configure(
        &mut self,
        conversation: &Conversation,
        width: usize,
        options: &RenderOptions<'_>,
    ) {
        let selection_changed = self.scope.as_ref() != conversation.scope();
        let format = Format {
            cwd: options.cwd.to_owned(),
            theme: options.theme.clone(),
            detail: options.detail,
            thinking: options.thinking,
            details_hint: options.details_hint().to_owned(),
        };
        if selection_changed || self.format.as_ref() != Some(&format) {
            self.layouts.clear();
            self.scope = conversation.scope().cloned();
            self.format = Some(format);
        }
        self.layouts
            .retain(|(_, measured_width), _| measured_width.abs_diff(width) <= 1);
    }

    fn blocks<'a>(
        conversation: &'a Conversation,
        rows: Rows,
        options: &RenderOptions<'_>,
    ) -> Vec<Block<'a>> {
        let thinking = options.thinking != ThinkingVisibility::Hidden;
        let (mut previous, mut visible_before) = match rows {
            Rows::Mutable => conversation.before_mutable(thinking),
            Rows::Pending => (None, conversation.has_published_prefix()),
            Rows::All | Rows::Sealed => (None, false),
        };
        conversation
            .segments(rows)
            .into_iter()
            .map(|segment| {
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
                visible_before |= segment.visible(thinking);
                Block { key, segment, gap }
            })
            .collect()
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
            .layouts
            .get(&(block.key, width))
            .is_none_or(|layout| layout.revision != version)
        {
            let content = Self::layout_segment(&block.segment, width, options);
            self.layouts.insert(
                (block.key, width),
                Layout {
                    revision: version,
                    content,
                },
            );
        }
        &self.layouts[&(block.key, width)]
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

    pub(super) fn publication(
        &mut self,
        conversation: &Conversation,
        width: usize,
        selection: Rows,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        self.configure(conversation, width, options);
        let mut rows = Vec::new();
        for block in Self::blocks(conversation, selection, options) {
            // Sealed native output is transferred to the terminal, not kept
            // as a second full scrollback in the viewport's layout cache.
            let body = Self::layout_segment(&block.segment, width, options).rows;
            if body.is_empty() {
                continue;
            }
            if block.gap {
                rows.push(Line::default());
            }
            rows.extend(body);
        }
        rows
    }

    fn shift(
        &mut self,
        blocks: &[Block<'_>],
        mut point: Point,
        mut delta: isize,
        revision: u64,
        width: usize,
        options: &RenderOptions<'_>,
    ) -> Point {
        while delta < 0 {
            if point.row == 0 {
                if point.block == 0 {
                    break;
                }
                point.block -= 1;
                point.row = self.height(&blocks[point.block], revision, width, options);
            }
            let take = point.row.min(delta.unsigned_abs());
            point.row -= take;
            delta += take as isize;
        }
        while delta > 0 && point.block < blocks.len() {
            let remaining = self.height(&blocks[point.block], revision, width, options) - point.row;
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
        blocks: &[Block<'_>],
        items: &[TranscriptItem],
        budget: usize,
        width: usize,
        revision: u64,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        if budget == 0 {
            return vec![];
        }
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
        let focus = blocks.iter().rfind(|block| matches!(&block.segment, Segment::Item(TranscriptItem::ActivityGroup(group)) if group.activities.iter().any(|activity| activity.state == ion_core::ActivityState::Running)))
            .or_else(|| blocks.iter().rfind(|block| !self.layout(block, revision, width, options).content.rows.is_empty()));
        let Some(block) = focus else { return rows };
        let layout = self.layout(block, revision, width, options);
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

    pub(super) fn window(
        &mut self,
        conversation: &Conversation,
        view: &mut ConversationView,
        (width, budget): (usize, usize),
        inline: bool,
        active: bool,
        options: &RenderOptions<'_>,
    ) -> Vec<Line<'static>> {
        self.configure(conversation, width, options);
        if view.scope.as_ref() != conversation.scope() {
            view.follow_end();
            view.scope = conversation.scope().cloned();
        }
        let rows = if inline && !view.reading {
            Rows::Mutable
        } else {
            Rows::All
        };
        let blocks = Self::blocks(conversation, rows, options);
        let keys: HashSet<_> = blocks.iter().map(|block| block.key).collect();
        self.layouts.retain(|(key, _), _| keys.contains(key));
        if rows == Rows::Mutable
            && self.layouts.capacity() > self.layouts.len().saturating_add(16).saturating_mul(4)
        {
            // Returning from a long fullscreen browse must release the old
            // table too; HashMap retention itself scans table capacity.
            self.layouts.shrink_to_fit();
        }
        let revision = conversation.revision();
        let tail = Point {
            block: blocks.len(),
            row: 0,
        };
        let back = isize::try_from(budget).expect("terminal row budget fits isize");
        let mut start = if view.reading {
            view.anchor
                .as_ref()
                .and_then(|anchor| {
                    blocks
                        .iter()
                        .enumerate()
                        .find_map(|(index, block)| {
                            block.project_anchor(anchor).map(|point| (index, point))
                        })
                        .map(|(block, point)| {
                            let layout = self.layout(&blocks[block], revision, width, options);
                            let row = point.row(layout, blocks[block].gap);
                            Point { block, row }
                        })
                })
                .unwrap_or_else(|| self.shift(&blocks, tail, -back, revision, width, options))
        } else {
            self.shift(&blocks, tail, -back, revision, width, options)
        };
        let movement = std::mem::take(&mut view.movement);
        start = self.shift(&blocks, start, movement, revision, width, options);
        if view.reading && movement > 0 && start.block == blocks.len() {
            view.follow_end();
            return self.window(conversation, view, (width, budget), inline, active, options);
        }
        let mut rows = Vec::new();
        let mut first = None;
        let mut point = start;
        while point.block < blocks.len() && rows.len() < budget {
            let block = &blocks[point.block];
            let layout = self.layout(block, revision, width, options);
            let body = &layout.content.rows;
            let gap = usize::from(!body.is_empty() && block.gap);
            if point.row >= body.len() + gap {
                point.block += 1;
                point.row = 0;
                continue;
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
                rows.push(body[point.row - gap].clone());
            }
            point.row += 1;
        }
        view.at_start = start.block == 0 && start.row == 0;
        // If the last fitted row ends a block, trailing hidden reasoning
        // is not another scroll step. Use the visible end for page crossing.
        while point.block < blocks.len()
            && point.row == self.height(&blocks[point.block], revision, width, options)
        {
            point.block += 1;
            point.row = 0;
        }
        view.at_end = point.block == blocks.len();
        view.last_top = first;
        if view.reading && (movement != 0 || view.anchor.is_none()) {
            view.anchor = first;
        }
        if active && !view.reading && (start.block > 0 || start.row > 0) {
            let active_turn = conversation.live().and_then(|live| {
                live.projection()
                    .items
                    .iter()
                    .find_map(super::transcript_item_turn)
            });
            // In fullscreen the tail can clip settled history while the entire
            // active turn still fits. Only collapse that view if we are losing
            // current-turn content, not merely because the Session has grown.
            let current_content_clipped = inline || active_turn.is_none_or(|turn| {
                blocks.iter().enumerate().take(start.block + 1).any(|(index, block)| {
                    matches!(&block.segment, Segment::Item(item) if super::transcript_item_turn(item) == Some(turn))
                        && (index < start.block || start.row > usize::from(block.gap))
                })
            });
            if current_content_clipped {
                return self.focused(
                    &blocks,
                    conversation.mutable_items(),
                    budget,
                    width,
                    revision,
                    options,
                );
            }
        }
        rows
    }
}
