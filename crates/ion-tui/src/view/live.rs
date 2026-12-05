use ion_core::LiveTail;

use super::{
    markdown,
    row::{Row, Rows},
    style::{DIM, THINK},
};

#[derive(Default)]
pub(super) struct MarkdownCut {
    scanned: usize,
    stable: usize,
    block: Block,
}

#[derive(Default)]
enum Block {
    #[default]
    Plain,
    Header(usize),
    Table,
    Fence(u8, usize),
}

impl MarkdownCut {
    pub(super) fn advance(&mut self, text: &str) -> usize {
        for line in text[self.scanned..].split_inclusive('\n') {
            if !line.ends_with('\n') {
                break;
            }
            let start = self.scanned;
            self.scanned += line.len();
            let line = line.trim();
            if let Block::Fence(c, n) = self.block {
                let (mark, len, rest) = fence(line);
                if mark == c && len >= n && rest.is_empty() {
                    self.block = Block::Plain;
                    self.stable = self.scanned;
                }
                continue;
            }
            match self.block {
                Block::Header(n) if columns(line, separator) == Some(n) => {
                    self.block = Block::Table;
                    continue;
                }
                Block::Table if columns(line, |_| true).is_some() => continue,
                _ => self.stable = start,
            }
            let (mark, n, rest) = fence(line);
            self.block = if n >= 3 && (mark == b'~' || !rest.contains('`')) {
                Block::Fence(mark, n)
            } else if let Some(n) = columns(line, |cell| !cell.is_empty()) {
                Block::Header(n)
            } else {
                self.stable = self.scanned;
                Block::Plain
            };
        }
        self.stable
    }
}

fn fence(line: &str) -> (u8, usize, &str) {
    let c = line.as_bytes().first().copied().unwrap_or_default();
    let n = if matches!(c, b'`' | b'~') {
        line.bytes().take_while(|&b| b == c).count()
    } else {
        0
    };
    (c, n, line[n..].trim())
}

fn columns(line: &str, valid: impl Fn(&str) -> bool) -> Option<usize> {
    let mut escaped = false;
    let mut pipe = false;
    let mut n = 0;
    let mut start = 0;
    for (i, c) in line.char_indices() {
        if c == '|' && !escaped {
            pipe = true;
            if i != 0 {
                if !valid(line[start..i].trim()) {
                    return None;
                }
                n += 1;
            }
            start = i + 1;
        }
        escaped = c == '\\' && !escaped;
    }
    if start < line.len() {
        if !valid(line[start..].trim()) {
            return None;
        }
        n += 1;
    }
    (pipe && n != 0).then_some(n)
}

fn separator(s: &str) -> bool {
    let s = s.strip_prefix(':').unwrap_or(s);
    let s = s.strip_suffix(':').unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b == b'-')
}

#[derive(Clone, Copy)]
pub(super) enum LiveOffset {
    Reasoning(usize),
    Text(usize),
}

#[derive(Default)]
pub(crate) struct LiveRows {
    geometry: (u16, bool),
    text_len: usize,
    reasoning_len: usize,
    text: Rows,
    reasoning: Rows,
}

impl LiveRows {
    pub fn update(&mut self, live: &LiveTail, w: u16, thinking: bool, append: bool) {
        if !append || self.geometry != (w, thinking) {
            *self = Self {
                geometry: (w, thinking),
                ..Self::default()
            };
        }
        if self.text_len != live.text.len() {
            self.text = markdown::render(&live.text, w);
            self.text_len = live.text.len();
        }
        if thinking && self.reasoning_len != live.reasoning.len() {
            let mut rows = Rows::default();
            let rail = Row::plain("  │ ", DIM);
            rows.literal(&live.reasoning, THINK, &rail, &rail, w, 0);
            self.reasoning = rows;
            self.reasoning_len = live.reasoning.len();
        }
    }

    pub(super) fn offset(&self, row: usize) -> Option<LiveOffset> {
        let n = self.reasoning.starts.len();
        if row < n {
            Some(LiveOffset::Reasoning(self.reasoning.starts[row]))
        } else {
            self.text.starts.get(row - n).copied().map(LiveOffset::Text)
        }
    }

    pub fn slices(&self) -> [&[Row]; 2] {
        [&self.reasoning.rows, &self.text.rows]
    }
}
