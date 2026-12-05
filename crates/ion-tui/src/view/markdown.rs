use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::{Span, Style};

use super::{
    row::{Row, Rows},
    style::{BRAND, DIM, THINK, WARN},
};

pub(super) fn render(text: &str, w: u16) -> Rows {
    let mut md = Markdown {
        w,
        ..Markdown::default()
    };
    for (event, at) in Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH).into_offset_iter() {
        md.event(event, at);
    }
    md.flush();
    md.out
}

#[derive(Default)]
struct Markdown {
    w: u16,
    out: Rows,
    line: Vec<Span>,
    offsets: Vec<Range<usize>>,
    styles: Vec<Style>,
    links: Vec<Option<String>>,
    lists: Vec<List>,
    quotes: usize,
    code: bool,
    html: bool,
    blank: bool,
}

#[derive(Default)]
struct List {
    n: Option<u64>,
    marker: Option<String>,
    indent: usize,
}

impl Markdown {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or(if self.quotes == 0 {
            Style::default()
        } else {
            THINK
        })
    }

    fn add(&mut self, text: &str, style: Style, at: Range<usize>) {
        if !text.is_empty() {
            self.line.push(Span::new(text, style));
            self.offsets.push(at);
        }
    }

    fn event(&mut self, event: Event<'_>, at: Range<usize>) {
        match event {
            Event::Start(tag) => self.start(tag, at),
            Event::End(tag) => self.end(tag, at),
            Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => {
                let mut pos = at.start;
                for part in s.split_inclusive('\n') {
                    let line = part.strip_suffix('\n').unwrap_or(part);
                    let end = (pos + line.len()).min(at.end);
                    self.add(
                        line.strip_suffix('\r').unwrap_or(line),
                        self.style(),
                        pos..end,
                    );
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
                    fg: WARN.fg,
                    ..self.style()
                },
                at,
            ),
            Event::SoftBreak | Event::HardBreak => self.flush(),
            Event::Rule => {
                self.add(&"─".repeat(usize::from(self.w.min(24))), DIM, at);
                self.break_block();
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>, at: Range<usize>) {
        let style = self.style();
        match tag {
            Tag::Heading { .. } => self.styles.push(Style {
                dim: style.dim,
                italic: style.italic,
                ..BRAND
            }),
            Tag::Strong => self.styles.push(Style {
                bold: true,
                ..style
            }),
            Tag::Emphasis => self.styles.push(Style {
                italic: true,
                ..style
            }),
            Tag::Strikethrough => self.styles.push(Style { dim: true, ..style }),
            Tag::CodeBlock(kind) => {
                self.flush();
                self.code = true;
                if let CodeBlockKind::Fenced(info) = kind
                    && let Some(lang) = info.split_whitespace().next()
                {
                    self.add(lang, DIM, at);
                    self.flush();
                }
            }
            Tag::HtmlBlock => self.html = true,
            Tag::BlockQuote(_) => {
                self.flush();
                self.quotes += 1;
            }
            Tag::List(n) => {
                self.flush();
                self.lists.push(List {
                    n,
                    ..List::default()
                });
            }
            Tag::Item => {
                self.blank = false;
                if let Some(list) = self.lists.last_mut() {
                    let marker = list.n.map_or_else(|| "• ".into(), |n| format!("{n}. "));
                    if let Some(n) = &mut list.n {
                        *n = n.saturating_add(1);
                    }
                    list.indent = marker.chars().count();
                    list.marker = Some(marker);
                }
            }
            Tag::Link { dest_url, .. } => {
                let safe = dest_url.split_once("://").is_some_and(|(scheme, rest)| {
                    !rest.is_empty()
                        && (scheme.eq_ignore_ascii_case("http")
                            || scheme.eq_ignore_ascii_case("https"))
                }) && !dest_url.chars().any(char::is_control);
                self.links.push(safe.then(|| dest_url.into_string()));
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
            TagEnd::Paragraph => self.break_block(),
            TagEnd::HtmlBlock => {
                self.break_block();
                self.html = false;
            }
            TagEnd::CodeBlock => {
                self.break_block();
                self.code = false;
            }
            TagEnd::BlockQuote(_) => {
                self.break_block();
                self.quotes -= 1;
            }
            TagEnd::List(_) => {
                self.break_block();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush();
                if let Some(list) = self.lists.last_mut() {
                    list.marker = None;
                }
            }
            TagEnd::Link => {
                if let Some(Some(url)) = self.links.pop() {
                    self.add(&format!(" ({url})"), DIM, at.end..at.end);
                }
            }
            _ => {}
        }
    }

    fn break_block(&mut self) {
        self.flush();
        self.blank = !self.out.rows.is_empty();
    }

    fn flush(&mut self) {
        let Some(at) = self.offsets.first().map(|r| r.start) else {
            return;
        };
        let mut prefix = Row::plain("│ ".repeat(self.quotes), DIM);
        let mut next = prefix.clone();
        for list in &mut self.lists {
            let indent = " ".repeat(list.indent);
            prefix.push(
                list.marker.take().as_deref().unwrap_or(&indent),
                Style::default(),
            );
            next.push(&indent, Style::default());
        }
        if self.code {
            prefix.push("│ ", DIM);
            next.push("│ ", DIM);
        }
        if std::mem::take(&mut self.blank) {
            self.out.push(Row::default(), at.saturating_sub(1));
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
