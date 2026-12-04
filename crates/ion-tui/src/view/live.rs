use ion_core::LiveTail;

use crate::display::spans;

#[derive(Default)]
pub(super) struct Markdown {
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

impl Markdown {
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

#[derive(Default)]
struct Wrapped {
    rows: Vec<String>,
    stable_rows: usize,
    stable: usize,
}

impl Wrapped {
    fn extend(&mut self, s: &str, cut: usize, w: u16) {
        self.rows.truncate(self.stable_rows);
        if cut > self.stable {
            let prefix = &s[self.stable..cut];
            let prefix = prefix.strip_suffix('\n').unwrap_or(prefix);
            let prefix = prefix.strip_suffix('\r').unwrap_or(prefix);
            self.rows.extend(spans(prefix, w).map(|r| prefix[r].into()));
            self.stable_rows = self.rows.len();
            self.stable = cut;
        }
        if cut < s.len() {
            let suffix = &s[cut..];
            self.rows.extend(spans(suffix, w).map(|r| suffix[r].into()));
        }
    }
}

#[derive(Default)]
pub(crate) struct LiveRows {
    geometry: (u16, bool),
    text: Wrapped,
    markdown: Markdown,
    reasoning: Wrapped,
    tools: Vec<String>,
}

impl LiveRows {
    pub fn update(&mut self, live: &LiveTail, w: u16, detail: bool, append: bool) {
        if !append || self.geometry != (w, detail) {
            *self = Self {
                geometry: (w, detail),
                ..Self::default()
            };
        }
        if detail {
            let s = &live.reasoning;
            let cut = s.rfind('\n').map_or(0, |i| i + 1);
            self.reasoning.extend(s, cut, w);
        }
        let cut = self.markdown.advance(&live.text);
        self.text.extend(&live.text, cut, w);
        self.tools.clear();
        for tool in &live.active_tools {
            let s = format!("{tool} · running");
            self.tools.extend(spans(&s, w).map(|r| s[r].into()));
        }
    }

    pub fn slices(&self) -> [&[String]; 3] {
        [&self.reasoning.rows, &self.text.rows, &self.tools]
    }
}
