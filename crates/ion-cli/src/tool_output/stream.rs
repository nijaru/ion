//! Text presentation of a captured stream, not an emulation of its terminal.

use std::ops::Range;

use ratatui::text::{Line, Span};

use crate::display_text::{Component, MappedLine, Mapping, Origin};

pub(super) fn mapped_line(text: &str, component: Component, byte: usize) -> MappedLine {
    if !text.bytes().any(|ch| matches!(ch, b'\x1b' | b'\r')) {
        return literal(text, component, byte);
    }

    // Parse each physical line independently. A truncated preview can contain
    // nonadjacent head and tail bytes; an unfinished escape must not hide
    // diagnostics on the following line.
    let mut parser = vte::Parser::new();
    let mut display = DisplayRuns::default();
    for (start, ch) in text.char_indices() {
        let end = start + ch.len_utf8();
        display.current = start..end;
        parser.advance(&mut display, &text.as_bytes()[start..end]);
    }

    if display.runs.is_empty() {
        return literal("", component, byte);
    }
    let mut line = MappedLine::default();
    let mut offset = 0;
    for run in display.runs {
        line.line
            .spans
            .push(Span::raw(text[run.clone()].to_owned()));
        line.map.push(Mapping {
            display: offset..offset + run.len(),
            origin: Origin::Component {
                component,
                bytes: byte + run.start..byte + run.end,
            },
            linear: true,
        });
        offset += run.len();
    }
    line
}

fn literal(text: &str, component: Component, byte: usize) -> MappedLine {
    MappedLine::component(Line::from(Span::raw(text.to_owned())), component, byte)
}

#[derive(Default)]
struct DisplayRuns {
    current: Range<usize>,
    runs: Vec<Range<usize>>,
    carriage_return: bool,
}

impl DisplayRuns {
    fn keep(&mut self) {
        // Match the live preview: show the latest text written on a progress
        // line. A bare trailing CR does not replace that text.
        if std::mem::take(&mut self.carriage_return) {
            self.runs.clear();
        }
        if let Some(last) = self.runs.last_mut()
            && last.end == self.current.start
        {
            last.end = self.current.end;
        } else {
            self.runs.push(self.current.clone());
        }
    }
}

impl vte::Perform for DisplayRuns {
    fn print(&mut self, _ch: char) {
        self.keep();
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => self.carriage_return = true,
            b'\t' => self.keep(),
            _ => {}
        }
    }
}
