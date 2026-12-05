use std::{borrow::Cow, collections::VecDeque, mem::size_of};

use ion_core::{Item, ItemKind, LiveTail, transcript::ImageInfo};
use ion_wire::{ContentPart, Message};

use crate::Style;

use super::{
    artifact::Preview,
    live::{LiveOffset, MarkdownCut},
    markdown,
    row::{Row, Rows},
    style::{BOLD, BRAND, DIM, THINK, WARN},
    tool,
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
        Layout::new(item, w, false, false, true, None)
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
        first: bool,
        preview: Option<&Preview>,
    ) -> Self {
        Self {
            rows: Layout::new(item, w, false, thinking, first, preview)
                .rows
                .into(),
            w,
            words: matches!(item.kind, ItemKind::User(_) | ItemKind::Steer(_)),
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
        let text = part_text(part);
        if matches!(
            (offset, part),
            (LiveOffset::Text(_), ContentPart::Text(_))
                | (LiveOffset::Reasoning(_), ContentPart::Reasoning { .. })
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

fn part_text(part: &ContentPart) -> Cow<'_, str> {
    match part {
        ContentPart::Text(s) | ContentPart::Reasoning { text: s, .. } => s.as_str().into(),
        ContentPart::Image(img) => tool::image(&ImageInfo::from(img)).into(),
        ContentPart::ToolCall { name, args, .. } => format!("{name} {args}").into(),
        ContentPart::ToolResult { name, text, .. } => format!("{name}\n{text}").into(),
    }
}

fn message(
    out: &mut Rows,
    msg: &Message,
    w: u16,
    detail: bool,
    thinking: bool,
    user: Option<&str>,
) {
    let mut at = usize::from(user.is_some());
    let mut prompt = user;
    for part in &msg.parts {
        let text = part_text(part);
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
                ContentPart::Text(_) => {
                    let md = markdown::render(&text, w);
                    for (row, off) in md.rows.into_iter().zip(md.starts) {
                        out.push(row, at + off);
                    }
                }
                ContentPart::Reasoning { .. } if thinking => {
                    let rail = Row::plain("  │ ", DIM);
                    out.literal(&text, THINK, &rail, &rail, w, at);
                }
                ContentPart::Image(_) => plain(out, &text, DIM, w, at),
                ContentPart::ToolCall { .. } | ContentPart::ToolResult { .. } if detail => {
                    plain(out, &text, DIM, w, at);
                }
                _ => {}
            }
        }
        at += text.len() + 1;
    }
}

fn plain(out: &mut Rows, text: &str, style: Style, w: u16, at: usize) {
    out.literal(text, style, &Row::default(), &Row::default(), w, at);
}

pub(super) struct Layout {
    pub rows: Vec<Row>,
    pub starts: Vec<usize>,
}

impl Layout {
    pub fn new(
        item: &Item,
        w: u16,
        detail: bool,
        thinking: bool,
        first: bool,
        preview: Option<&Preview>,
    ) -> Self {
        let mut out = Rows::default();
        match &item.kind {
            ItemKind::User(msg) | ItemKind::Steer(msg) => {
                if !first && matches!(item.kind, ItemKind::User(_)) {
                    out.push(Row::default(), 0);
                }
                let gutter = if matches!(item.kind, ItemKind::User(_)) {
                    "› "
                } else {
                    "Steer › "
                };
                message(&mut out, msg, w, detail, thinking, Some(gutter));
            }
            ItemKind::Assistant(msg) => {
                message(&mut out, msg, w, detail, thinking, None);
                if !first && !out.rows.is_empty() {
                    out.rows.insert(0, Row::default());
                    out.starts.insert(0, 0);
                }
            }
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
        Self {
            rows: out.rows,
            starts: out.starts,
        }
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.rows.capacity() * size_of::<Row>()
            + self.starts.capacity() * size_of::<usize>()
            + self.rows.iter().map(Row::bytes).sum::<usize>()
    }
}
