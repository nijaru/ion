pub(super) mod cut;

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::{Span, Style};

use super::{
    row::{Row, Rows},
    style::{BORDER, CODE, LINK, THINK},
};

#[path = "syntax.rs"]
mod syntax;
pub(super) use syntax::Syntax;
mod references;
mod table;
use table::Table;

const OPTIONS: Options = Options::ENABLE_STRIKETHROUGH
    .union(Options::ENABLE_TABLES)
    .union(Options::ENABLE_TASKLISTS);

pub(super) fn visible(text: &str) -> bool {
    Parser::new_ext(text, OPTIONS).any(|event| match event {
        Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => !s.is_empty(),
        Event::Code(_)
        | Event::Rule
        | Event::TaskListMarker(_)
        | Event::Start(Tag::Table(_) | Tag::Image { .. }) => true,
        Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => !info.trim().is_empty(),
        _ => false,
    })
}

pub(super) fn render(text: &str, w: u16) -> Rows {
    let mut out = Rows::default();
    append(&mut out, text, 0, w, false);
    out
}

// Only the last top-level block can still grow (including lazy continuations).
#[derive(Default)]
pub(super) struct OpenBlock {
    pub base: usize,
    pub rows: usize,
    pub paragraph: bool,
    pub pending_inline: bool,
}

pub(super) fn append(out: &mut Rows, text: &str, base: usize, w: u16, blank: bool) -> OpenBlock {
    parse(
        out,
        text,
        base,
        Markdown {
            w,
            blank,
            ..Default::default()
        },
        Parser::new_ext(text, OPTIONS).into_offset_iter(),
    )
}

// Parse in paragraph context: an indented line or `2. text` can continue prose,
// while a setext underline changes the entire block. The prefix stands in for
// the previous line; never publish it or use it as a source checkpoint.
pub(super) fn continue_paragraph(
    out: &mut Rows,
    text: &str,
    base: usize,
    w: u16,
    soft: bool,
) -> Option<bool> {
    const PREFIX: &str = "x\n";
    let src = format!("{PREFIX}{text}");
    let mut events = Parser::new_ext(&src, OPTIONS).into_offset_iter().peekable();
    if !matches!(events.peek(), Some((Event::Start(Tag::Paragraph), at)) if at.end == src.len()) {
        return None;
    }
    let mut md = Markdown {
        w,
        ..Default::default()
    };
    let incoming = if soft {
        let row = out.rows.pop()?;
        let start = out.starts.pop()?;
        // A wrap may start inside emphasis, code or a link. Carry the styled
        // row, not a source slice. Only its first byte can start a new row.
        md.offsets = vec![start..start; row.spans.len()];
        md.line = row.spans;
        Some((out.rows.len(), row.wrap, row.continuation))
    } else {
        None
    };
    let events = events
        .filter(|(event, at)| at.end > PREFIX.len() || soft && matches!(event, Event::SoftBreak));
    let block = parse(out, &src, base - PREFIX.len(), md, events);
    if let Some((i, wrap, continuation)) = incoming {
        out.rows[i].wrap = wrap;
        out.rows[i].continuation = continuation;
    }
    Some(block.pending_inline)
}

fn parse<'a>(
    out: &mut Rows,
    text: &'a str,
    base: usize,
    mut md: Markdown,
    events: impl Iterator<Item = (Event<'a>, Range<usize>)>,
) -> OpenBlock {
    md.out = std::mem::take(out);
    let mut last = None;
    let mut depth = 0;
    // The parser can split plain filenames and URLs at Markdown punctuation
    // (notably underscores). Merge only literal neighbors: escapes, entities
    // and indented code must keep their own source offsets.
    let mut events = events.peekable();
    while let Some((mut event, mut at)) = events.next() {
        if let Event::Text(s) = &event
            && !md.code
            && s.as_ref() == &text[at.clone()]
        {
            while let Some((Event::Text(next), range)) = events.peek()
                && range.start == at.end
                && next.as_ref() == &text[range.clone()]
            {
                at.end = range.end;
                events.next();
            }
            event = Event::Text(text[at.clone()].into());
        }
        if depth == 0 {
            let closed = match event {
                Event::Rule | Event::Start(Tag::Heading { .. }) => true,
                Event::Start(Tag::Paragraph | Tag::BlockQuote(_) | Tag::Table(_)) => {
                    text[at.end..].contains('\n')
                }
                _ => false,
            };
            last = (!closed).then(|| {
                let start = text[..at.start].rfind('\n').map_or(0, |i| i + 1);
                OpenBlock {
                    base: base + start,
                    rows: md.out.rows.len(),
                    paragraph: matches!(event, Event::Start(Tag::Paragraph)),
                    pending_inline: false,
                }
            });
        }
        // Unmatched delimiters may acquire a partner on a later line. Resolved
        // formatting arrives as tags, not literal text, and can be checkpointed.
        if let Some(block) = &mut last
            && block.paragraph
            && let Event::Text(s) = &event
            && s.contains(['*', '_', '~', '`', '[', '<'])
        {
            block.pending_inline = true;
        }
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => (),
        }
        md.event(event, base + at.start..base + at.end);
    }
    md.flush();
    *out = md.out;
    last.unwrap_or(OpenBlock {
        base: base + text.len(),
        rows: out.rows.len(),
        ..Default::default()
    })
}

#[derive(Default)]
struct Markdown {
    w: u16,
    out: Rows,
    line: Vec<Span>,
    offsets: Vec<Range<usize>>,
    styles: Vec<Style>,
    links: Vec<Link>,
    table: Option<Table>,
    containers: Vec<Container>,
    paragraph: bool,
    code: bool,
    syntax: Option<Syntax>,
    html: bool,
    blank: bool,
}

struct Link {
    target: Option<(String, Style)>,
    text: String,
}

enum Container {
    Quote,
    List(List),
}

#[derive(Default)]
struct List {
    n: Option<u64>,
    marker: Option<String>,
    indent: usize,
}

impl Markdown {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_else(|| {
            if self
                .containers
                .iter()
                .any(|c| matches!(c, Container::Quote))
            {
                THINK
            } else {
                Style::default()
            }
        })
    }

    fn add(&mut self, text: &str, style: Style, at: Range<usize>) {
        if let Some(link) = self.links.last_mut() {
            link.text.push_str(text);
        }
        if let Some(table) = &mut self.table {
            table.add(text, style);
        } else if !text.is_empty() {
            self.line.push(Span::new(text, style));
            self.offsets.push(at);
        }
    }

    fn event(&mut self, event: Event<'_>, at: Range<usize>) {
        let plain = matches!(event, Event::Text(_));
        match event {
            Event::Start(tag) => self.start(tag, at),
            Event::End(tag) => self.end(tag, at),
            Event::InlineHtml(s)
                if self.table.is_some()
                    && ["<br>", "<br/>", "<br />"]
                        .iter()
                        .any(|tag| s.eq_ignore_ascii_case(tag)) =>
            {
                self.add("\n", self.style(), at);
            }
            Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => {
                let mut pos = at.start;
                for part in s.split_inclusive('\n') {
                    let line = part.strip_suffix('\n').unwrap_or(part);
                    let end = (pos + line.len()).min(at.end);
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    if let Some(syntax) = &mut self.syntax {
                        syntax.line(line, pos..end, &mut self.line, &mut self.offsets);
                    } else if !self.code && !self.html && self.links.is_empty() && plain {
                        self.prose(line, pos..end);
                    } else {
                        self.add(line, self.style(), pos..end);
                    }
                    if part.ends_with('\n') {
                        if self.line.is_empty() {
                            self.line.push(Span::new("", self.style()));
                            self.offsets.push(pos..end);
                        }
                        self.flush();
                    }
                    pos = (pos + part.len()).min(at.end);
                }
            }
            Event::Code(s) => self.add(
                &s,
                Style {
                    fg: CODE.fg,
                    ..self.style()
                },
                at,
            ),
            Event::SoftBreak if self.paragraph => self.add(" ", self.style(), at),
            Event::SoftBreak | Event::HardBreak => {
                if let Some(link) = self.links.last_mut() {
                    link.text.push(' ');
                }
                if let Some(table) = &mut self.table {
                    table.add(" ", Style::default());
                } else {
                    self.flush();
                }
            }
            Event::TaskListMarker(done) => {
                if let Some(Container::List(list)) = self.containers.last_mut()
                    && let Some(marker) = &mut list.marker
                {
                    if list.n.is_none() {
                        marker.clear();
                    }
                    marker.push_str(if done { "✓ " } else { "☐ " });
                    list.indent = marker.chars().count();
                    if self.line.is_empty() {
                        self.line.push(Span::new("", self.style()));
                        self.offsets.push(at);
                    }
                }
            }
            Event::Rule => {
                // A rule is decoration, not a run with a width-dependent
                // continuation offset. Fit it beside the quote/list rail.
                let rail: usize = self
                    .containers
                    .iter()
                    .map(|c| match c {
                        Container::Quote => 2,
                        Container::List(list) => list.indent,
                    })
                    .sum();
                let w = usize::from(self.w.max(1));
                let inner = if rail < w { w - rail } else { w };
                self.add(&"─".repeat(inner.min(24)), BORDER, at);
                self.break_block();
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>, at: Range<usize>) {
        let style = self.style();
        let image = matches!(tag, Tag::Image { .. });
        match tag {
            Tag::Paragraph => self.paragraph = self.containers.is_empty(),
            Tag::Heading { level, .. } => {
                let style = Style {
                    bold: true,
                    underline: level == HeadingLevel::H1,
                    ..style
                };
                self.styles.push(style);
                if level >= HeadingLevel::H3 {
                    self.add(
                        &format!("{} ", "#".repeat(level as usize)),
                        style,
                        at.start..at.start,
                    );
                }
            }
            Tag::Strong => self.styles.push(Style {
                bold: true,
                ..style
            }),
            Tag::Emphasis => self.styles.push(Style {
                italic: true,
                ..style
            }),
            Tag::Strikethrough => self.styles.push(Style {
                strike: true,
                ..style
            }),
            Tag::CodeBlock(kind) => {
                self.flush();
                self.code = true;
                if let CodeBlockKind::Fenced(info) = kind
                    && let Some(lang) = info.split_whitespace().next()
                {
                    self.syntax = Syntax::new(lang, at.len());
                    self.add(lang, CODE, at);
                    self.flush();
                }
            }
            Tag::HtmlBlock => self.html = true,
            Tag::BlockQuote(_) => {
                self.flush();
                self.containers.push(Container::Quote);
            }
            Tag::List(n) => {
                self.flush();
                self.containers.push(Container::List(List {
                    n,
                    ..List::default()
                }));
            }
            Tag::Item => {
                if let Some(Container::List(list)) = self.containers.last_mut() {
                    self.blank &= list.indent == 0;
                    let marker = list.n.map_or_else(|| "• ".into(), |n| format!("{n}. "));
                    if let Some(n) = &mut list.n {
                        *n = n.saturating_add(1);
                    }
                    list.indent = marker.chars().count();
                    list.marker = Some(marker);
                }
            }
            Tag::Table(align) => {
                self.flush();
                self.table = Some(Table::new(at.start, align));
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.row(at.start);
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.cell();
                }
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                if image {
                    self.add("![", style, at.start..at.start);
                }
                let role = references::destination(&dest_url);
                self.links.push(Link {
                    target: role.map(|style| (dest_url.into_string(), style)),
                    text: String::new(),
                });
                self.styles.push(if let Some(role) = role {
                    Style {
                        fg: role.fg,
                        underline: style.underline || role.underline,
                        ..style
                    }
                } else {
                    style
                });
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd, at: Range<usize>) {
        match tag {
            TagEnd::Heading(_) => {
                self.break_block();
                self.styles.pop();
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Paragraph => {
                self.break_block();
                self.paragraph = false;
            }
            TagEnd::HtmlBlock => {
                self.break_block();
                self.html = false;
            }
            TagEnd::CodeBlock => {
                self.break_block();
                self.code = false;
                self.syntax = None;
            }
            TagEnd::BlockQuote(_) | TagEnd::List(_) => {
                self.break_block();
                self.containers.pop();
            }
            TagEnd::Item => {
                self.flush();
                if let Some(Container::List(list)) = self.containers.last_mut() {
                    list.marker = None;
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    if std::mem::take(&mut self.blank) {
                        self.out.push(Row::default(), table.at.saturating_sub(1));
                    }
                    let rails = self.prefixes();
                    table.render(&mut self.out, self.w, rails);
                    self.break_block();
                }
            }
            TagEnd::Link | TagEnd::Image => {
                self.styles.pop();
                let Some(Link { target, text }) = self.links.pop() else {
                    return;
                };
                if tag == TagEnd::Image {
                    let end = if text.trim().is_empty() {
                        "image]"
                    } else {
                        "]"
                    };
                    self.add(end, self.style(), at.end..at.end);
                }
                if let Some((url, role)) = target
                    && text.trim() != url
                {
                    self.add(&format!(" ({url})"), role, at.end..at.end);
                }
            }
            _ => {}
        }
    }

    fn break_block(&mut self) {
        self.flush();
        self.blank = self.out.emissions() != 0;
    }

    fn prefixes(&mut self) -> (Row, Row) {
        let mut prefix = Row::default();
        let mut next = Row::default();
        for container in &mut self.containers {
            let Container::List(list) = container else {
                prefix.push("│ ", BORDER);
                next.push("│ ", BORDER);
                continue;
            };
            let indent = " ".repeat(list.indent);
            prefix.push(
                list.marker.take().as_deref().unwrap_or(&indent),
                Style::default(),
            );
            next.push(&indent, Style::default());
        }
        if self.code {
            prefix.push("│ ", BORDER);
            next.push("│ ", BORDER);
        }
        (prefix, next)
    }

    fn flush(&mut self) {
        let Some(at) = self.offsets.first().map(|r| r.start) else {
            return;
        };
        let (prefix, next) = self.prefixes();
        if std::mem::take(&mut self.blank) {
            self.out.push(Row::default(), at.saturating_sub(1));
        }
        if self.paragraph && self.out.publish_prose(&mut self.line, at) {
            self.line.clear();
            self.offsets.clear();
            return;
        }
        self.out.wrap(
            &self.line,
            |i, off| {
                self.offsets
                    .get(i)
                    .map_or(at, |r| (r.start + off).min(r.end))
            },
            (&prefix, &next),
            self.w,
            !(self.code || self.html),
        );
        self.line.clear();
        self.offsets.clear();
    }
}
