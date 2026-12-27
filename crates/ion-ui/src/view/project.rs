use std::{borrow::Cow, collections::VecDeque, mem::size_of, sync::Arc};

use ion_ai::{ContentPart, Message};
use ion_session::{Item, ItemKind, LiveTail, transcript::ImageInfo};

use crate::Style;

use super::{
    Anchor,
    artifact::Preview,
    live::LiveOffset,
    markdown::{self, cut::MarkdownCut},
    prompt,
    row::{Row, Rows},
    style::{BRAND, DIM, PROMPT, THINK, WARN},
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
        let detail = Detail::Inline(tool::ToolDisplay::default().inline_diffs);
        let mut pending = Compact::new(item, w, false, detail, None);
        let mut rows = Vec::new();
        while let Some(row) = pending.row() {
            rows.push(row.text());
            pending.advance(item);
        }
        rows
    }
}

pub(crate) struct Compact {
    rows: VecDeque<Row>,
    w: u16,
    prompt: Option<prompt::Cursor>,
    shrinks: Vec<u16>,
}

impl Compact {
    pub(crate) fn new(
        item: &Item,
        w: u16,
        lead_blank: bool,
        detail: Detail,
        preview: Option<&Preview>,
    ) -> Self {
        let cursor = match Source::new(item, w, detail, false, lead_blank, preview) {
            Source::Ready(rows) => return Self::from_rows(rows, w),
            Source::Prompt(cursor) => cursor,
        };
        let mut pending = Self {
            rows: VecDeque::new(),
            w,
            prompt: Some(cursor),
            shrinks: Vec::new(),
        };
        pending.fill(item);
        if lead_blank && !pending.done() {
            pending.rows.push_front(Row::default());
        }
        pending
    }

    pub(crate) fn from_rows(rows: Rows, w: u16) -> Self {
        Self {
            rows: rows.rows.into(),
            w,
            prompt: None,
            shrinks: Vec::new(),
        }
    }

    pub(crate) fn resize(&mut self, w: u16) {
        if w < self.w {
            // Preserve each earlier wrap boundary, including for source rows
            // not yet staged. Growth never joins already published lines.
            if self.prompt.is_some() {
                self.shrinks.push(w);
            }
            self.rewrap(w);
            self.w = w;
        }
    }

    fn rewrap(&mut self, w: u16) {
        let empty = Row::default();
        let mut rows = Rows::default();
        for row in self.rows.drain(..) {
            if self.prompt.is_some() && row.prefix != 0 {
                prompt(&mut rows, &row.content(), w, 0);
            } else {
                rows.wrap(&row.spans, |_, _| 0, (&empty, &empty), w, false);
            }
        }
        self.rows = rows.rows.into();
    }

    fn fill(&mut self, item: &Item) {
        if self.rows.is_empty()
            && let Some(line) = self.prompt.as_mut().and_then(|p| p.next(item))
        {
            self.rows.push_back(line.render());
            for i in 0..self.shrinks.len() {
                self.rewrap(self.shrinks[i]);
            }
        }
    }

    pub(crate) fn row(&self) -> Option<&Row> {
        self.rows.front()
    }

    pub(crate) fn staged_len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn keep_tail(&mut self, limit: usize) {
        // Only tool and compaction cuts can be reclaimed from scrollback.
        debug_assert!(self.prompt.is_none());
        self.rows.drain(..self.rows.len().saturating_sub(limit));
    }

    pub(crate) fn advance(&mut self, item: &Item) {
        self.rows.pop_front();
        self.fill(item);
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

pub(super) fn part_text(part: &ContentPart) -> Option<Cow<'_, str>> {
    Some(match part {
        ContentPart::Text(s)
        | ContentPart::ResponsesText { text: s, .. }
        | ContentPart::Reasoning { text: s, .. } => s.as_str().into(),
        ContentPart::Image(img) => tool::image(&ImageInfo::from(img)).into(),
        ContentPart::ToolCall { .. } | ContentPart::ToolResult { .. } => return None,
    })
}

fn prompt(out: &mut Rows, text: &str, w: u16, at: usize) {
    let rail = Row::plain("┃ ", PROMPT);
    out.wrap(
        &[crate::Span::new(text, PROMPT)],
        |_, off| at + off,
        (&rail, &rail),
        w,
        true,
    );
}

pub(super) fn reasoning(out: &mut Rows, text: &str, w: u16, at: usize) {
    let empty = Row::default();
    out.wrap(
        &[crate::Span::new(text, THINK)],
        |_, off| at + off,
        (&empty, &empty),
        w,
        true,
    );
}

pub(super) fn collapsed_thought(w: u16) -> Row {
    Row::plain("Thinking…", THINK).clipped(w)
}

fn assistant(out: &mut Rows, msg: &Message, w: u16, thinking: bool) {
    let mut at = 0;
    let mut after_thought = false;
    let mut pending_text = String::new();
    let mut pending_spans: Vec<(usize, usize, usize)> = Vec::new();
    let flush_text = |out: &mut Rows,
                      pending_text: &mut String,
                      pending_spans: &mut Vec<(usize, usize, usize)>,
                      after_thought: &mut bool| {
        if pending_text.is_empty() {
            pending_spans.clear();
            return;
        }
        let before = out.rows.len();
        if pending_spans.len() == 1 {
            markdown::append(out, pending_text, pending_spans[0].2, w, *after_thought);
        } else {
            // Render into fresh Rows so Rows::push()'s monotonic clamp against
            // earlier reasoning rows does not flatten buffer-local offsets before remapping.
            let mut md = Rows::default();
            markdown::append(&mut md, pending_text, 1, w, *after_thought);
            for (row, start) in md.rows.into_iter().zip(md.starts) {
                let mapped = if start == 0 {
                    pending_spans[0].2.saturating_sub(1)
                } else {
                    let off = start - 1;
                    pending_spans
                        .iter()
                        .find(|&&(b0, b1, _)| off >= b0 && off < b1)
                        .or_else(|| pending_spans.last())
                        .map_or(off, |&(b0, _, src)| src + off.saturating_sub(b0))
                };
                out.push(row, mapped);
            }
        }
        *after_thought &= out.rows.len() == before;
        pending_text.clear();
        pending_spans.clear();
    };
    for part in &msg.parts {
        let Some(text) = part_text(part) else {
            continue;
        };
        match part {
            ContentPart::Text(_) | ContentPart::ResponsesText { .. } => {
                let start = pending_text.len();
                pending_text.push_str(&text);
                let end = pending_text.len();
                if end > start {
                    pending_spans.push((start, end, at));
                }
            }
            ContentPart::Reasoning { .. } if !text.is_empty() => {
                flush_text(
                    out,
                    &mut pending_text,
                    &mut pending_spans,
                    &mut after_thought,
                );
                if thinking {
                    reasoning(out, text.trim_end_matches(['\r', '\n']), w, at);
                } else if !after_thought {
                    out.push(collapsed_thought(w), at);
                }
                after_thought = true;
            }
            ContentPart::Image(_) => {
                flush_text(
                    out,
                    &mut pending_text,
                    &mut pending_spans,
                    &mut after_thought,
                );
                if std::mem::take(&mut after_thought) {
                    out.push(Row::default(), at.saturating_sub(1));
                }
                plain(out, &text, DIM, w, at);
            }
            _ => {}
        }
        at += text.len() + 1;
    }
    flush_text(
        out,
        &mut pending_text,
        &mut pending_spans,
        &mut after_thought,
    );
}

fn prose(out: &mut Rows, text: &str, w: u16, at: usize) {
    let md = markdown::render(text, w);
    for (row, off) in md.rows.into_iter().zip(md.starts) {
        out.push(row, at + off);
    }
}

fn plain(out: &mut Rows, text: &str, style: Style, w: u16, at: usize) {
    out.literal(text, style, &Row::default(), &Row::default(), w, at);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ItemGroup {
    Message,
    OperatorOutput,
    Tool,
    Other,
}

impl ItemGroup {
    pub(crate) fn lead_blank(self, prev: Option<Self>, expanded: bool) -> bool {
        // An invisible assistant commit ends a batch, not the visual run of tools.
        prev.is_some()
            && self != Self::OperatorOutput
            && (expanded || self != Self::Tool || prev != Some(Self::Tool))
    }
}

pub(crate) fn has_reasoning(item: &Item) -> bool {
    matches!(&item.kind, ItemKind::Assistant(msg) if msg.parts.iter().any(|part|
        matches!(part, ContentPart::Reasoning { text, .. } if !text.is_empty())
    ))
}

pub(crate) fn item_group(item: &Item) -> Option<ItemGroup> {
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
        ItemKind::Assistant(msg) if !msg.parts.iter().any(assistant_part) => {
            return None;
        }
        ItemKind::Peer { .. }
        | ItemKind::User(_)
        | ItemKind::Steer(_)
        | ItemKind::Assistant(_)
        | ItemKind::Operator(_) => ItemGroup::Message,
        ItemKind::Tool {
            operator: false, ..
        } => ItemGroup::Tool,
        ItemKind::Tool {
            operator: true,
            tool,
            ..
        } if tool == "bash" => ItemGroup::OperatorOutput,
        ItemKind::Tool { operator: true, .. } => ItemGroup::Other,
        ItemKind::Compaction { .. } | ItemKind::Notice(_) => ItemGroup::Other,
    })
}

pub(crate) fn last_group(items: &[Item]) -> Option<ItemGroup> {
    items.iter().rev().find_map(item_group)
}

// Assistant commits delimit batches even when their only visible content
// is a thinking marker. Operator commands are never model calls.
pub(crate) fn batch_member(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::Tool {
            operator: false,
            ..
        }
    )
}

pub(crate) fn tool_batch(items: &[Item], start: usize) -> &[Item] {
    let rest = &items[start..];
    let len = rest.iter().take_while(|item| batch_member(item)).count();
    &rest[..len]
}

fn assistant_part(part: &ContentPart) -> bool {
    match part {
        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => markdown::visible(s),
        ContentPart::Reasoning { text, .. } => !text.is_empty(),
        ContentPart::Image(_) => true,
        _ => false,
    }
}

#[derive(Clone)]
pub(super) enum Projection {
    Ready(Arc<Rows>),
    Prompt(Arc<prompt::Index>),
}

impl Projection {
    pub fn new(
        item: &Item,
        w: u16,
        detail: Detail,
        thinking: bool,
        lead_blank: bool,
        preview: Option<&Preview>,
    ) -> Self {
        match Source::new(item, w, detail, thinking, lead_blank, preview) {
            Source::Ready(rows) => Self::Ready(Arc::new(rows)),
            Source::Prompt(cursor) => {
                Self::Prompt(Arc::new(prompt::Index::new(item, cursor, lead_blank)))
            }
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Ready(layout) => layout.rows.len(),
            Self::Prompt(index) => index.len,
        }
    }

    pub fn bytes(&self) -> usize {
        match self {
            Self::Ready(layout) => layout.bytes(),
            Self::Prompt(index) => index.bytes(),
        }
    }

    pub fn rows<'a>(&'a self, item: &'a Item, skip: usize) -> impl Iterator<Item = Cow<'a, Row>> {
        let (ready, prompt) = match self {
            Self::Ready(layout) => (layout.rows.get(skip..).unwrap_or_default(), None),
            Self::Prompt(index) => (&[][..], Some(index.rows(item, skip))),
        };
        ready
            .iter()
            .map(Cow::Borrowed)
            .chain(prompt.into_iter().flatten().map(|(row, _)| Cow::Owned(row)))
    }

    // The inline dock holds a suffix by reference. Reuse ready rows (including
    // any tool heading needed for clipping); only materialize missing rows.
    pub fn tail(self, item: &Item, limit: usize) -> Arc<Rows> {
        match self {
            Self::Ready(layout) => layout,
            Self::Prompt(index) => {
                let (rows, starts) = index.rows(item, index.len.saturating_sub(limit)).unzip();
                Arc::new(Rows { rows, starts })
            }
        }
    }

    pub fn anchor(&self, item: &Item, row: usize) -> Option<Anchor> {
        match self {
            Self::Ready(layout) => layout.anchor(item.id, row),
            Self::Prompt(index) => Some(Anchor::Item {
                id: item.id,
                source: index.source(item, row)?,
                sub_row: 0,
            }),
        }
    }

    pub fn row_at(&self, item: &Item, source: usize, sub_row: usize) -> usize {
        match self {
            Self::Ready(layout) => layout.row_at(source, sub_row),
            Self::Prompt(index) => index.row_at(item, source),
        }
    }
}

enum Source {
    Ready(Rows),
    Prompt(prompt::Cursor),
}

impl Source {
    fn new(
        item: &Item,
        w: u16,
        detail: Detail,
        thinking: bool,
        lead_blank: bool,
        preview: Option<&Preview>,
    ) -> Self {
        let mut out = Rows::default();
        match &item.kind {
            ItemKind::User(_) | ItemKind::Steer(_) | ItemKind::Operator(_) => {
                return Self::Prompt(prompt::Cursor::new(w));
            }
            ItemKind::Peer { mail, text } => {
                use ion_session::MailKind;
                let kind = match &mail.kind {
                    MailKind::Note { quiet: true } => "Quiet note",
                    MailKind::Note { quiet: false } => "Note",
                    MailKind::Question => "Question",
                    MailKind::Reply { .. } => "Reply",
                };
                out.push(
                    Row::plain(format!("{kind} from {}", mail.from), BRAND).clipped(w),
                    0,
                );
                plain(&mut out, text, Style::default(), w, 1);
            }
            ItemKind::Assistant(msg) => assistant(&mut out, msg, w, thinking),
            ItemKind::Tool { .. } => out = tool::render(&item.kind, w, detail, preview),
            ItemKind::Compaction {
                local_fallback,
                summary,
                pinned,
                covered_through,
            } => {
                let label = if *local_fallback {
                    "local fallback"
                } else {
                    "summarized"
                };
                let mut title = format!("Compaction · {label} through #{}", covered_through.0);
                if !detail.expanded() {
                    title.push_str(" (Ctrl+O for summary)");
                }
                out.push(Row::plain(title, BRAND).clipped(w), 0);
                if detail.expanded() {
                    prose(&mut out, summary, w, 1);
                }
                if detail.expanded() && !pinned.is_empty() {
                    plain(
                        &mut out,
                        &format!("Pinned\n{}", pinned.join("\n")),
                        DIM,
                        w,
                        summary.len() + 2,
                    );
                }
            }
            ItemKind::Notice(s) => {
                let empty = Row::default();
                out.wrap(
                    &[crate::Span::new(s, WARN)],
                    |_, off| off,
                    (&empty, &empty),
                    w,
                    true,
                );
            }
        }
        if lead_blank && !out.rows.is_empty() {
            out.rows.insert(0, Row::default());
            out.starts.insert(0, 0);
        }
        Self::Ready(out)
    }
}

impl Rows {
    fn anchor(&self, id: ion_session::ItemId, row: usize) -> Option<Anchor> {
        let source = *self.starts.get(row)?;
        let first = self.starts.partition_point(|&at| at < source);
        Some(Anchor::Item {
            id,
            source,
            sub_row: row - first,
        })
    }

    fn row_at(&self, source: usize, sub_row: usize) -> usize {
        super::row::row_at(&self.starts, source, sub_row)
    }

    fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.rows.capacity() * size_of::<Row>()
            + self.starts.capacity() * size_of::<usize>()
            + self.rows.iter().map(Row::bytes).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use ion_ai::Role;
    use ion_session::{ItemId, Seq, ToolStatus};

    use super::{
        super::{ToolDisplay, Viewport},
        *,
    };

    #[test]
    fn compaction_discloses_markdown_and_pins_only_in_history() {
        let item = Item {
            id: ItemId {
                seq: Seq(8),
                sub: 0,
            },
            kind: ItemKind::Compaction {
                local_fallback: false,
                covered_through: Seq(7),
                summary: "**Summary** of changes".into(),
                pinned: vec!["keep".into()],
            },
        };
        let inline = Projection::new(&item, 80, Detail::Inline(true), false, false, None)
            .tail(&item, usize::MAX);
        assert_eq!(inline.rows.len(), 1);
        assert_eq!(
            inline.rows[0].text(),
            "Compaction · summarized through #7 (Ctrl+O for summary)"
        );
        let history = Projection::new(&item, 13, Detail::Expanded, false, false, None)
            .tail(&item, usize::MAX);
        assert_eq!(
            history.rows[1..].iter().map(Row::text).collect::<Vec<_>>(),
            ["Summary of", "changes", "Pinned", "keep"]
        );
    }

    #[test]
    fn scanning_history_does_not_keep_every_item_in_the_group_cache() {
        let mut view = Viewport::default();
        for seq in 1..=10_000 {
            let item = Item {
                id: ItemId {
                    seq: Seq(seq),
                    sub: 0,
                },
                kind: ItemKind::Operator("pwd".into()),
            };
            assert_eq!(view.group(&item), Some(ItemGroup::Message));
            assert!(view.groups.len() <= 2 * super::super::Cache::CAP);
        }
    }

    #[test]
    fn cached_groups_keep_thinking_visibility_and_tool_neighbors() {
        let tool = |name: &str| ItemKind::Tool {
            evidence: Default::default(),
            call_id: name.into(),
            tool: name.into(),
            operator: false,
            target: None,
            status: ToolStatus::Ok,
            preview: String::new(),
            artifact: None,
            images: vec![],
            children: Default::default(),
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
                        source: None,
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
            let rows = view.snapshot(&items, [&[]; 5], 20);
            assert_eq!(rows.iter().any(|row| row.text() == "reasoning"), thinking);
            assert_eq!(rows.iter().any(|row| row.text() == "Thinking…"), !thinking);
            let cached = view.groups.clone();
            for item in &items {
                assert_eq!(cached[&item.id], item_group(item));
            }
            assert_eq!(view.detail(&items, 0), Detail::Single { diffs: true });
            assert_eq!(view.detail(&items, 2), Detail::Single { diffs: true });
            assert_eq!(rows, view.snapshot(&items, [&[]; 5], 20));
            assert_eq!(cached, view.groups);
        }
    }

    #[test]
    fn coalesces_signed_assistant_text_fragments_without_breaking_markdown() {
        let item = Item {
            id: ItemId {
                seq: Seq(1),
                sub: 0,
            },
            kind: ItemKind::Assistant(Message {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::Text("**hel".into()),
                    ContentPart::Reasoning {
                        text: String::new(),
                        sig: Some(ion_ai::OpaqueSig {
                            provider: ion_ai::ProviderId("google".into()),
                            payload: serde_json::json!({"target":"text","thoughtSignature":"s1"}),
                        }),
                        source: None,
                    },
                    ContentPart::Text("lo** world".into()),
                ],
            }),
        };
        let rows = Projector::compact(&item, 80);
        assert_eq!(rows, vec!["hello world"]);
    }
}
