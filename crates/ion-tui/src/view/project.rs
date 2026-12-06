use std::{borrow::Cow, collections::VecDeque, mem::size_of};

use ion_core::{Item, ItemKind, LiveTail, transcript::ImageInfo};
use ion_wire::{ContentPart, Message};

use crate::Style;

use super::{
    Anchor,
    artifact::Preview,
    live::{LiveOffset, MarkdownCut},
    markdown,
    row::{Row, Rows},
    style::{BOLD, BORDER, BRAND, DIM, THINK, WARN},
    tool::{self, Detail},
};

pub struct Projector;

pub struct LiveProjection<'a> {
    pub complete: &'a str,
    pub held: &'a str,
}

impl Projector {
    pub fn live(live: &LiveTail) -> LiveProjection<'_> {
        let cut = MarkdownCut::default().advance(&live.text);
        let (complete, held) = live.text.split_at(cut);
        LiveProjection { complete, held }
    }

    pub fn compact(item: &Item, w: u16) -> Vec<String> {
        Layout::new(item, w, Detail::Inline(true), false, false, None)
            .rows
            .into_iter()
            .map(|row| row.text())
            .collect()
    }
}

pub(crate) struct Compact {
    rows: VecDeque<Row>,
    w: u16,
    words: bool,
}

impl Compact {
    pub(crate) fn new(
        item: &Item,
        w: u16,
        thinking: bool,
        lead_blank: bool,
        detail: Detail,
        preview: Option<&Preview>,
    ) -> Self {
        Self {
            rows: Layout::new(item, w, detail, thinking, lead_blank, preview)
                .rows
                .into(),
            w,
            words: matches!(item.kind, ItemKind::User(_) | ItemKind::Steer(_)),
        }
    }

    pub(crate) fn from_rows(rows: Rows, w: u16) -> Self {
        Self {
            rows: rows.rows.into(),
            w,
            words: false,
        }
    }

    pub(crate) fn resize(&mut self, w: u16) {
        if w < self.w {
            // Published lines cannot be reflowed with the rows still waiting to scroll.
            let empty = Row::default();
            let mut rows = Rows::default();
            for row in self.rows.drain(..) {
                rows.wrap(&row.spans, |_, _| 0, (&empty, &empty), w, self.words);
            }
            self.rows = rows.rows.into();
            self.w = w;
        }
    }

    pub(crate) fn row(&self) -> Option<&Row> {
        self.rows.front()
    }

    pub(crate) fn advance(&mut self) {
        self.rows.pop_front();
    }

    pub(crate) fn done(&self) -> bool {
        self.rows.is_empty()
    }
}

pub(super) fn assistant_source(item: &Item, offset: LiveOffset) -> Option<usize> {
    let ItemKind::Assistant(msg) = &item.kind else {
        return None;
    };
    let mut source = 0;
    let mut at = match offset {
        LiveOffset::Reasoning(at) | LiveOffset::Text(at) => at,
    };
    let mut last = None;
    for part in &msg.parts {
        let Some(text) = part_text(part) else {
            continue;
        };
        if matches!(
            (offset, part),
            (
                LiveOffset::Text(_),
                ContentPart::Text(_) | ContentPart::ResponsesText { .. }
            ) | (LiveOffset::Reasoning(_), ContentPart::Reasoning { .. })
        ) {
            if at < text.len() {
                return Some(source + at);
            }
            at -= text.len();
            last = Some(source + text.len());
        }
        source += text.len() + 1;
    }
    last
}

fn part_text(part: &ContentPart) -> Option<Cow<'_, str>> {
    Some(match part {
        ContentPart::Text(s)
        | ContentPart::ResponsesText { text: s, .. }
        | ContentPart::Reasoning { text: s, .. } => s.as_str().into(),
        ContentPart::Image(img) => tool::image(&ImageInfo::from(img)).into(),
        ContentPart::ToolCall { .. } | ContentPart::ToolResult { .. } => return None,
    })
}

fn message(out: &mut Rows, msg: &Message, w: u16, thinking: bool, user: Option<&str>) {
    let mut at = usize::from(user.is_some());
    let mut prompt = user;
    for part in &msg.parts {
        let Some(text) = part_text(part) else {
            continue;
        };
        if user.is_some() {
            let prefix = prompt
                .take()
                .map_or_else(|| Row::plain("  ", DIM), |s| Row::plain(s, BRAND));
            out.wrap(
                &[crate::Span::new(text.as_ref(), BOLD)],
                |i, off| if i == 0 { at + off } else { at + text.len() },
                (&prefix, &Row::plain("  ", DIM)),
                w,
                true,
            );
        } else {
            match part {
                ContentPart::Text(_) | ContentPart::ResponsesText { .. } => {
                    let md = markdown::render(&text, w);
                    for (row, off) in md.rows.into_iter().zip(md.starts) {
                        out.push(row, at + off);
                    }
                }
                ContentPart::Reasoning { .. } if thinking => {
                    let rail = Row::plain("  │ ", BORDER);
                    out.literal(&text, THINK, &rail, &rail, w, at);
                }
                ContentPart::Image(_) => plain(out, &text, DIM, w, at),
                _ => {}
            }
        }
        at += text.len() + 1;
    }
}

fn plain(out: &mut Rows, text: &str, style: Style, w: u16, at: usize) {
    out.literal(text, style, &Row::default(), &Row::default(), w, at);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ItemGroup {
    Message,
    Tool,
    Other,
}

impl ItemGroup {
    pub(crate) fn lead_blank(self, prev: Option<Self>) -> bool {
        prev.is_some() && !(self == Self::Tool && prev == Some(Self::Tool))
    }
}

pub(crate) fn item_group(item: &Item, thinking: bool) -> Option<ItemGroup> {
    Some(match &item.kind {
        ItemKind::User(msg) | ItemKind::Steer(msg)
            if !msg.parts.iter().any(|p| {
                matches!(
                    p,
                    ContentPart::Text(_)
                        | ContentPart::ResponsesText { .. }
                        | ContentPart::Reasoning { .. }
                        | ContentPart::Image(_)
                )
            }) =>
        {
            return None;
        }
        ItemKind::Assistant(msg) if !msg.parts.iter().any(|p| assistant_part(p, thinking)) => {
            return None;
        }
        ItemKind::User(_) | ItemKind::Steer(_) | ItemKind::Assistant(_) => ItemGroup::Message,
        ItemKind::Tool { .. } => ItemGroup::Tool,
        ItemKind::Compaction { .. } | ItemKind::Notice(_) => ItemGroup::Other,
    })
}

pub(crate) fn last_group(items: &[Item], thinking: bool) -> Option<ItemGroup> {
    items
        .iter()
        .rev()
        .find_map(|item| item_group(item, thinking))
}

pub(crate) fn tool_run(items: &[Item], start: usize, thinking: bool) -> usize {
    start
        + items[start..]
            .iter()
            .take_while(|item| matches!(item_group(item, thinking), None | Some(ItemGroup::Tool)))
            .count()
}

fn assistant_part(part: &ContentPart, thinking: bool) -> bool {
    match part {
        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => markdown::visible(s),
        ContentPart::Reasoning { .. } => thinking,
        ContentPart::Image(_) => true,
        _ => false,
    }
}

pub(super) struct Layout {
    pub rows: Vec<Row>,
    pub starts: Vec<usize>,
}

impl Layout {
    pub fn new(
        item: &Item,
        w: u16,
        detail: Detail,
        thinking: bool,
        lead_blank: bool,
        preview: Option<&Preview>,
    ) -> Self {
        let mut out = Rows::default();
        match &item.kind {
            ItemKind::User(msg) | ItemKind::Steer(msg) => {
                let gutter = if matches!(item.kind, ItemKind::User(_)) {
                    "› "
                } else {
                    "Steer › "
                };
                message(&mut out, msg, w, thinking, Some(gutter));
            }
            ItemKind::Assistant(msg) => message(&mut out, msg, w, thinking, None),
            ItemKind::Tool { .. } => out = tool::render(&item.kind, w, detail, preview),
            ItemKind::Compaction {
                summary, pinned, ..
            } => {
                out.push(Row::plain("Compaction", BRAND), 0);
                plain(&mut out, summary, DIM, w, 1);
                if !pinned.is_empty() {
                    plain(
                        &mut out,
                        &format!("Pinned\n{}", pinned.join("\n")),
                        DIM,
                        w,
                        summary.len() + 2,
                    );
                }
            }
            ItemKind::Notice(s) => plain(&mut out, s, WARN, w, 0),
        }
        if lead_blank && !out.rows.is_empty() {
            out.rows.insert(0, Row::default());
            out.starts.insert(0, 0);
        }
        Self::from_rows(out)
    }

    pub fn from_rows(out: Rows) -> Self {
        Self {
            rows: out.rows,
            starts: out.starts,
        }
    }

    pub fn anchor(&self, id: ion_core::ItemId, row: usize) -> Option<Anchor> {
        let source = *self.starts.get(row)?;
        let first = self.starts.partition_point(|&at| at < source);
        Some(Anchor::Item {
            id,
            source,
            sub_row: row - first,
        })
    }

    pub fn row_at(&self, source: usize, sub_row: usize) -> usize {
        let first = self.starts.partition_point(|&at| at < source);
        let end = self.starts.partition_point(|&at| at <= source);
        first.saturating_add(sub_row).min(end.saturating_sub(1))
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.rows.capacity() * size_of::<Row>()
            + self.starts.capacity() * size_of::<usize>()
            + self.rows.iter().map(Row::bytes).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use ion_core::{ItemId, Seq, ToolStatus};
    use ion_wire::Role;

    use super::{
        super::{ToolDisplay, Viewport},
        *,
    };

    #[test]
    fn cached_groups_keep_thinking_visibility_and_tool_neighbors() {
        let tool = |name: &str| ItemKind::Tool {
            call_id: name.into(),
            tool: name.into(),
            target: None,
            status: ToolStatus::Ok,
            preview: String::new(),
            artifact: None,
            images: vec![],
        };
        let items = [
            tool("read"),
            ItemKind::Assistant(Message {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::Text("[hidden]: /hidden\n".into()),
                    ContentPart::Reasoning {
                        text: "reasoning".into(),
                        sig: None,
                    },
                ],
            }),
            tool("write"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| Item {
            id: ItemId {
                seq: Seq(i as u64 + 1),
                sub: 0,
            },
            kind,
        })
        .collect::<Vec<_>>();
        let mut view = Viewport::default();
        let tools = ToolDisplay {
            grouped: true,
            inline_diffs: true,
        };
        for thinking in [false, true, false, true] {
            view.set_geometry(80, false, thinking, tools);
            let rows = view.render(&items, [&[]; 4], 20, None);
            let cached = view.groups.clone();
            for item in &items {
                assert_eq!(cached[&(item.id, thinking)], item_group(item, thinking));
            }
            assert_eq!(
                view.detail(&items, 0),
                Detail::Branch {
                    last: thinking,
                    diffs: true
                }
            );
            assert_eq!(rows, view.render(&items, [&[]; 4], 20, None));
            assert_eq!(cached, view.groups);
        }
    }
}
