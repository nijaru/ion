use ion_core::LiveTail;

use super::{
    markdown,
    row::{Row, Rows},
    style::{BORDER, CODE, THINK},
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
    Fence {
        mark: u8,
        len: usize,
        body: usize,
    },
}

impl MarkdownCut {
    pub(super) fn advance(&mut self, text: &str) -> usize {
        for line in text[self.scanned..].split_inclusive('\n') {
            if !line.ends_with('\n') {
                break;
            }
            let start = self.scanned;
            self.scanned += line.len();
            let (mark, len, rest) = fence(line);
            if let Block::Fence {
                mark: c, len: n, ..
            } = self.block
            {
                if mark == c && len >= n && rest.is_empty() {
                    self.block = Block::Plain;
                    self.stable = self.scanned;
                }
                continue;
            }
            match self.block {
                Block::Header(n) if columns(line.trim(), separator) == Some(n) => {
                    self.block = Block::Table;
                    continue;
                }
                Block::Table if table_body(line) => continue,
                _ => self.stable = start,
            }
            self.block = if len >= 3 && (mark == b'~' || !rest.contains('`')) {
                Block::Fence {
                    mark,
                    len,
                    body: self.scanned,
                }
            } else if let Some(n) = columns(line.trim(), |_| true)
                && table_body(line)
            {
                Block::Header(n)
            } else {
                self.stable = self.scanned;
                Block::Plain
            };
        }
        self.stable
    }
}

fn table_body(line: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    matches!(Parser::new(line).next(), Some(Event::Start(Tag::Paragraph)))
}

fn fence(line: &str) -> (u8, usize, &str) {
    let src = line.trim_start_matches(' ');
    let line = if line.len() - src.len() <= 3 {
        src
    } else {
        line
    };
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

fn held(src: &str, at: usize, block: &Block, w: u16, has_stable: bool) -> Rows {
    let mut out = Rows::default();
    let text = &src[at..];
    if text.is_empty() {
        return out;
    }
    if let Block::Fence { mark, body, .. } = *block {
        let lang = fence(&src[at..body]).2.split_whitespace().next();
        let code = &src[body..];
        let start = code.rfind('\n').map_or(0, |i| i + 1);
        let line = &code[start..];
        let (c, _, rest) = fence(line);
        // A closing line is not code, even while its fence marker is still arriving.
        let code = if c == mark && rest.is_empty() {
            &code[..start]
        } else {
            code
        };
        let rail = Row::plain("│ ", BORDER);
        if has_stable && (lang.is_some() || !code.is_empty()) {
            out.push(Row::default(), at.saturating_sub(1));
        }
        if let Some(lang) = lang {
            out.literal(lang, CODE, &rail, &rail, w, at);
        }
        if !code.is_empty() {
            let text = code.strip_suffix('\n').unwrap_or(code);
            out.literal(
                text.strip_suffix('\r').unwrap_or(text),
                Default::default(),
                &rail,
                &rail,
                w,
                body,
            );
        }
    } else {
        let empty = Row::default();
        if has_stable
            && src[..at]
                .lines()
                .last()
                .is_some_and(|line| line.trim().is_empty())
        {
            out.push(Row::default(), at.saturating_sub(1));
        }
        out.wrap(
            &[crate::Span::new(text, Default::default())],
            |_, off| at + off,
            (&empty, &empty),
            w,
            true,
        );
    }
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LiveOffset {
    Reasoning(usize),
    Text(usize),
}

#[derive(Default)]
pub(crate) struct LiveRows {
    geometry: (u16, bool),
    text_len: usize,
    reasoning_len: usize,
    cut: MarkdownCut,
    stable_len: usize,
    stable: Rows,
    held: Rows,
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
            let stable = self.cut.advance(&live.text);
            if self.stable_len != stable {
                self.stable = markdown::render(&live.text[..stable], w);
                self.stable_len = stable;
            }
            self.held = held(
                &live.text,
                stable,
                &self.cut.block,
                w,
                !self.stable.rows.is_empty(),
            );
            self.text_len = live.text.len();
        }
        if thinking && self.reasoning_len != live.reasoning.len() {
            let mut rows = Rows::default();
            let rail = Row::plain("  │ ", BORDER);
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
            let row = row - n;
            self.stable
                .starts
                .get(row)
                .or_else(|| self.held.starts.get(row - self.stable.starts.len()))
                .copied()
                .map(LiveOffset::Text)
        }
    }

    pub fn slices(&self) -> [&[Row]; 3] {
        [&self.reasoning.rows, &self.stable.rows, &self.held.rows]
    }
}
