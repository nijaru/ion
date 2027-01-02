use std::{borrow::Cow, ops::Range};

use ion_ai::ContentPart;
use ion_session::{Item, ItemKind};
use ion_tui::screen::PublicationUnit;

use super::{Row, project::part_text, style::PROMPT};
use crate::{Span, display::printable_ascii};
use ion_tui::layout::{BreakPolicy, line};

// Offsets are local to a part. Keep the previous range so a seek can restore
// selection gaps and soft wraps without rendering the preceding row.
#[derive(Clone)]
pub(super) struct Cursor {
    part: usize,
    base: usize,
    start: usize,
    previous: Option<Range<usize>>,
    width: u16,
}

pub(super) enum Publication {
    Fixed(Row),
    Native(Vec<Span>),
}

pub(super) struct Line<'a> {
    text: Cow<'a, str>,
    range: Range<usize>,
    previous: Option<Range<usize>>,
    inner: u16,
    rail: bool,
    pub source: usize,
}

impl Line<'_> {
    pub fn render(self) -> Row {
        let mut row = if self.rail {
            let mut row = Row::plain(PublicationUnit::PROMPT_MARKER, PROMPT);
            row.prefix = PublicationUnit::PROMPT_MARKER.len();
            row.continuation.indent = 2;
            row
        } else {
            Row::default()
        };
        if let Some(last) = self.previous {
            row.join(&self.text, last, self.range.clone(), self.inner);
        }
        let line = &self.text[self.range];
        if printable_ascii(line) {
            row.push(line, PROMPT);
        } else {
            row.push_glyphs(line, self.inner, |_| PROMPT);
        }
        row
    }
}

impl Cursor {
    pub fn new(w: u16) -> Self {
        Self {
            part: 0,
            base: 1,
            start: 0,
            previous: None,
            width: w,
        }
    }

    pub fn resize(&mut self, w: u16) {
        self.width = w;
    }

    pub fn publication(&mut self, item: &Item, native: bool) -> Option<Publication> {
        if native && self.width > 2
            && let ItemKind::User(msg) = &item.kind
            && let Some(ContentPart::Text(text)) = msg.parts.get(self.part)
            // Don't turn an already published fixed prefix into a new prompt
            // after a resize, or rescan its suffix on every physical row.
            && (self.start == 0 || text.as_bytes()[self.start - 1] == b'\n')
            && text.len() - self.start > usize::from(self.width - 2)
        {
            let mut tail = &text[self.start..];
            let mut lines = Vec::new();
            for _ in 0..PublicationUnit::MAX_PROMPT_LINES {
                let pair = tail.split_once('\n');
                let body = pair.map_or(tail, |(s, _)| s.strip_suffix('\r').unwrap_or(s));
                if !printable_ascii(body) {
                    break;
                }
                lines.push(Span::new(body, PROMPT));
                let Some((_, rest)) = pair else {
                    self.finish_part(text.len());
                    break;
                };
                tail = rest;
                self.start = text.len() - tail.len();
            }
            if !lines.is_empty() {
                self.previous = None;
                return Some(Publication::Native(lines));
            }
        }
        self.next(item)
            .map(|line| Publication::Fixed(line.render()))
    }

    fn finish_part(&mut self, len: usize) {
        self.part += 1;
        self.base += len + 1;
        self.start = 0;
    }

    pub fn next<'a>(&mut self, item: &'a Item) -> Option<Line<'a>> {
        let text = match &item.kind {
            ItemKind::Operator(s) if self.part == 0 => Cow::Borrowed(s.as_str()),
            ItemKind::User(msg) | ItemKind::Steer(msg) => loop {
                if let Some(text) = part_text(msg.parts.get(self.part)?) {
                    break text;
                }
                self.part += 1;
            },
            _ => return None,
        };
        let rail = self.width > 2;
        let inner = if rail {
            self.width - 2
        } else {
            self.width.max(1)
        };
        let row = line(&text, self.start, inner, BreakPolicy::Prose);
        let range = row.range;
        let source = self.base + self.start;
        let previous = self.previous.take();
        if row.continues {
            self.start = row.consumed_to;
            self.previous = Some(range.clone());
        } else {
            self.finish_part(text.len());
        }
        Some(Line {
            text,
            range,
            previous,
            inner,
            rail,
            source,
        })
    }
}

pub(super) struct Index {
    checkpoints: Vec<Cursor>,
    stride: usize,
    lead: usize,
    pub len: usize,
}

impl Index {
    pub fn new(item: &Item, mut cursor: Cursor, lead: bool) -> Self {
        let mut checkpoints = Vec::new();
        let mut stride = 16;
        let mut len: usize = 0;
        loop {
            // Thin the index rather than letting a narrow terminal or a run
            // of newlines force the whole item out of the layout cache.
            if len.is_multiple_of(stride) {
                if checkpoints.len() == 4096 {
                    let mut keep = false;
                    checkpoints.retain(|_| {
                        keep = !keep;
                        keep
                    });
                    stride *= 2;
                }
                checkpoints.push(cursor.clone());
            }
            if cursor.next(item).is_none() {
                break;
            }
            len += 1;
        }
        let lead = usize::from(lead && len != 0);
        Self {
            checkpoints,
            stride,
            lead,
            len: len + lead,
        }
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>() + self.checkpoints.capacity() * size_of::<Cursor>()
    }

    fn seek(&self, item: &Item, row: usize) -> Cursor {
        let n = row.saturating_sub(self.lead).min(self.len - self.lead);
        let mut cursor = self.checkpoints[n / self.stride].clone();
        for _ in 0..n % self.stride {
            cursor.next(item);
        }
        cursor
    }

    pub fn rows<'a>(
        &self,
        item: &'a Item,
        skip: usize,
    ) -> impl Iterator<Item = (Row, usize)> + use<'a> {
        let mut cursor = self.seek(item, skip);
        (skip < self.lead)
            .then(|| (Row::default(), 0))
            .into_iter()
            .chain(std::iter::from_fn(move || {
                let line = cursor.next(item)?;
                let source = line.source;
                Some((line.render(), source))
            }))
    }

    pub fn source(&self, item: &Item, row: usize) -> Option<usize> {
        if row < self.lead {
            return Some(0);
        }
        Some(self.seek(item, row).next(item)?.source)
    }

    pub fn row_at(&self, item: &Item, source: usize) -> usize {
        let i = self
            .checkpoints
            .partition_point(|c| c.base + c.start <= source)
            .saturating_sub(1);
        let mut cursor = self.checkpoints[i].clone();
        let mut row = self.lead + i * self.stride;
        while let Some(line) = cursor.next(item) {
            if line.source > source {
                break;
            }
            row += 1;
        }
        row.saturating_sub(1)
    }
}
