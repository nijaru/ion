use std::mem::size_of;

use ion_core::{Item, ItemKind, LiveTail, ToolStatus, transcript::ImageInfo};
use ion_wire::{ContentPart, Message};

use crate::display::spans;

use super::live::{LiveOffset, Markdown};

pub struct Projector;

pub struct LiveProjection<'a> {
    pub complete: &'a str,
    pub held: &'a str,
}

impl Projector {
    pub fn live(live: &LiveTail) -> LiveProjection<'_> {
        let cut = Markdown::default().advance(&live.text);
        let (complete, held) = live.text.split_at(cut);
        LiveProjection { complete, held }
    }

    pub fn compact(item: &Item, w: u16) -> Vec<String> {
        let mut item = Compact::new(item);
        std::iter::from_fn(|| {
            let (line, next) = item.row(w)?;
            let line = line.to_owned();
            item.advance(next);
            Some(line)
        })
        .collect()
    }
}

pub(crate) struct Compact {
    text: String,
    at: Option<usize>,
    one_row: bool,
}

impl Compact {
    pub(crate) fn new(item: &Item) -> Self {
        let doc = document(item, false);
        let at = (!matches!(item.kind, ItemKind::Assistant(_))
            || doc
                .text
                .split_inclusive('\n')
                .any(|line| !matches!(line, "\n" | "\r\n")))
        .then_some(0);
        Self {
            text: doc.text,
            at,
            one_row: matches!(item.kind, ItemKind::Tool { .. }),
        }
    }

    pub(crate) fn row(&self, w: u16) -> Option<(&str, Option<usize>)> {
        let at = self.at?;
        let s = &self.text[at..];
        let end = spans(s, w).next()?.end;
        let next = if self.one_row || end == s.len() {
            None
        } else {
            let newline = if s[end..].starts_with("\r\n") {
                2
            } else {
                usize::from(s[end..].starts_with('\n'))
            };
            Some(at + end + newline)
        };
        Some((&s[..end], next))
    }

    pub(crate) fn advance(&mut self, next: Option<usize>) {
        self.at = next;
    }

    pub(crate) fn done(&self) -> bool {
        self.at.is_none()
    }
}

fn label(tool: &str, target: Option<&str>) -> String {
    target.map_or_else(|| tool.into(), |target| format!("{tool} {target}"))
}

fn image(img: &ImageInfo) -> String {
    let size = if img.bytes < 1024 {
        format!("{} B", img.bytes)
    } else {
        format!("{} KiB", img.bytes.div_ceil(1024))
    };
    format!("[image: {}, {size}]", img.media_type)
}

fn tool_header(tool: &str, status: ToolStatus, preview: &str, partial: bool) -> String {
    match status {
        ToolStatus::Ok
            if partial
                || ["[output omitted]", "[output truncated", "[diff truncated"]
                    .iter()
                    .any(|s| preview.contains(s)) =>
        {
            format!("{tool} · ok (partial output)")
        }
        ToolStatus::Ok => format!("{tool} · ok"),
        ToolStatus::Error => preview
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map_or_else(
                || format!("{tool} · error"),
                |line| format!("{tool} · error: {line}"),
            ),
        ToolStatus::Skipped => format!("{tool} · skipped"),
        ToolStatus::Unknown => format!("{tool} · outcome unknown"),
    }
}

#[derive(Default)]
struct Document {
    text: String,
    source: usize,
    starts: Vec<(usize, usize)>,
}

impl Document {
    fn part(&mut self, s: &str, visible: bool) {
        if visible {
            self.starts.push((self.text.len(), self.source));
            self.text.push_str(s);
        }
        self.source += s.len();
    }
}

fn message(doc: &mut Document, msg: &Message, detail: bool) {
    let mut line = false;
    for part in &msg.parts {
        let (text, visible) = part_text(part, detail);
        doc.part("\n", visible && line);
        doc.part(&text, visible);
        line |= visible && !text.is_empty();
    }
}

fn part_text(part: &ContentPart, detail: bool) -> (String, bool) {
    match part {
        ContentPart::Text(s) => (s.clone(), true),
        ContentPart::Image(img) => (image(&ImageInfo::from(img)), true),
        ContentPart::Reasoning { text, .. } => (format!("Reasoning\n{text}"), detail),
        ContentPart::ToolCall { name, args, .. } => (format!("{name} {args}"), detail),
        ContentPart::ToolResult { name, text, .. } => (format!("{name}\n{text}"), detail),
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
        source += 1;
        let (text, _) = part_text(part, true);
        let prefix = match (offset, part) {
            (LiveOffset::Text(_), ContentPart::Text(_)) => Some(0),
            (LiveOffset::Reasoning(_), ContentPart::Reasoning { .. }) => Some("Reasoning\n".len()),
            _ => None,
        };
        if let Some(n) = prefix {
            let len = text.len() - n;
            if at < len {
                return Some(source + n + at);
            }
            at -= len;
            last = Some(source + text.len());
        }
        source += text.len();
    }
    last
}

fn document(item: &Item, detail: bool) -> Document {
    let mut doc = Document::default();
    match &item.kind {
        ItemKind::User(msg) | ItemKind::Steer(msg) | ItemKind::Assistant(msg) => {
            match item.kind {
                ItemKind::User(_) => doc.part("› ", true),
                ItemKind::Steer(_) => doc.part("Steer › ", true),
                _ => {}
            }
            message(&mut doc, msg, detail);
        }
        ItemKind::Tool {
            tool,
            status,
            preview,
            artifact,
            target,
            images,
            ..
        } => {
            let header = tool_header(
                &label(tool, target.as_deref()),
                *status,
                preview,
                artifact.as_ref().is_some_and(|a| !a.complete),
            );
            doc.part(&header, true);
            if !preview.is_empty() {
                doc.part("\n", detail);
                doc.part(preview, detail);
            }
            for img in images {
                doc.part(&format!("\n{}", image(img)), detail);
            }
            if let Some(artifact) = artifact {
                let id: String = artifact.id.0.chars().take(12).collect();
                let label = if artifact.complete {
                    "full output captured"
                } else {
                    "partial output captured"
                };
                doc.part(&format!("\n[{label}: artifact {id}]"), detail);
            }
        }
        ItemKind::Compaction {
            summary, pinned, ..
        } => {
            doc.part("Compaction\n", true);
            doc.part(summary, true);
            if !pinned.is_empty() {
                doc.part(&format!("\nPinned\n{}", pinned.join("\n")), detail);
            }
        }
        ItemKind::Notice(s) => doc.part(s, true),
    }
    doc
}

pub(super) struct Layout {
    pub rows: Vec<String>,
    pub starts: Vec<usize>,
}

impl Layout {
    pub fn new(item: &Item, w: u16, detail: bool) -> Self {
        let doc = document(item, detail);
        let limit = if !detail && matches!(item.kind, ItemKind::Tool { .. }) {
            1
        } else {
            usize::MAX
        };
        let mut out = Self {
            rows: Vec::new(),
            starts: Vec::new(),
        };
        let mut i = 0;
        for r in spans(&doc.text, w).take(limit) {
            while doc.starts.get(i + 1).is_some_and(|&(at, _)| at <= r.start) {
                i += 1;
            }
            let (at, source) = doc.starts.get(i).copied().unwrap_or_default();
            out.starts.push(source + r.start - at);
            out.rows.push(doc.text[r].into());
        }
        out
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.rows.capacity() * size_of::<String>()
            + self.starts.capacity() * size_of::<usize>()
            + self.rows.iter().map(String::capacity).sum::<usize>()
    }
}
