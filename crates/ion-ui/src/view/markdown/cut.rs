#[derive(Default)]
pub(in crate::view) struct MarkdownCut {
    scanned: usize,
    stable: usize,
    pub(in crate::view) block: Block,
}

#[derive(Default)]
pub(in crate::view) enum Block {
    #[default]
    Plain,
    Header(usize),
    Table,
    Fence {
        mark: u8,
        len: usize,
        body: usize,
        containers: Vec<Container>,
    },
}

#[derive(Clone, Copy)]
pub(in crate::view) enum Container {
    Quote,
    List(usize),
}

impl MarkdownCut {
    pub(in crate::view) fn advance(&mut self, text: &str) -> usize {
        for line in text[self.scanned..].split_inclusive('\n') {
            if !line.ends_with('\n') {
                break;
            }
            let start = self.scanned;
            self.scanned += line.len();
            if let Block::Fence {
                mark,
                len,
                ref containers,
                ..
            } = self.block
            {
                if let Some(src) = inside(line, containers) {
                    let (c, n, rest) = fence(src);
                    if c == mark && n >= len && rest.is_empty() {
                        self.block = Block::Plain;
                        self.stable = self.scanned;
                    }
                    continue;
                }
                self.block = Block::Plain;
            }
            let (src, containers) = opening(line);
            let (mark, len, rest) = fence(src);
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
                    containers,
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

// A flat bullet starts a fresh row. Simple prose can resume at a visual
// word boundary, but not at a source newline. Keep the block checkpoint
// for later syntax (e.g. a setext underline) that changes the entire block.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::view) enum Line {
    Prose,
    Bullet(char),
}

pub(in crate::view) fn resumable(text: &str) -> Option<Line> {
    let kind = match text.chars().next()? {
        mark @ ('-' | '+' | '*') => Line::Bullet(mark),
        _ => Line::Prose,
    };
    for line in text.lines() {
        match kind {
            Line::Prose => {
                if !line.starts_with(char::is_alphabetic)
                    || line.ends_with(' ')
                    || !line.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
                {
                    return None;
                }
            }
            Line::Bullet(mark) => {
                // A new item closes inline formatting in the preceding one.
                // Exclude block openers and document-wide reference definitions.
                let body = line.strip_prefix(mark)?.strip_prefix(' ')?;
                if !body
                    .trim_start_matches(['*', '_', '`'])
                    .starts_with(char::is_alphanumeric)
                    || body.starts_with("```")
                    || body.contains(['[', '<', '|'])
                {
                    return None;
                }
            }
        }
    }
    Some(kind)
}

fn table_body(line: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    matches!(Parser::new(line).next(), Some(Event::Start(Tag::Paragraph)))
}

fn unindent(line: &str) -> &str {
    let n = line.bytes().take(3).take_while(|&b| b == b' ').count();
    &line[n..]
}

fn quote(line: &str) -> Option<&str> {
    let rest = unindent(line).strip_prefix('>')?;
    Some(rest.strip_prefix([' ', '\t']).unwrap_or(rest))
}

pub(in crate::view) fn opening(mut line: &str) -> (&str, Vec<Container>) {
    let mut containers = Vec::new();
    loop {
        if let Some(rest) = quote(line) {
            containers.push(Container::Quote);
            line = rest;
            continue;
        }
        let src = unindent(line);
        let digits = src.bytes().take_while(u8::is_ascii_digit).count();
        let marker = if (1..=9).contains(&digits) && src[digits..].starts_with(['.', ')']) {
            digits + 1
        } else if src.starts_with(['-', '+', '*']) {
            1
        } else {
            break;
        };
        let spaces = src[marker..].bytes().take_while(|&b| b == b' ').count();
        if !(1..=4).contains(&spaces) {
            break;
        }
        let rest = &src[marker + spaces..];
        containers.push(Container::List(line.len() - rest.len()));
        line = rest;
    }
    (line, containers)
}

pub(in crate::view) fn inside<'a>(mut line: &'a str, containers: &[Container]) -> Option<&'a str> {
    for &container in containers {
        line = match container {
            Container::Quote => quote(line)?,
            Container::List(_) if line.trim().is_empty() => line.trim_start_matches(' '),
            Container::List(n) => {
                let indent = line.as_bytes().get(..n)?;
                if indent.iter().any(|&b| b != b' ') {
                    return None;
                }
                &line[n..]
            }
        };
    }
    Some(line)
}

pub(in crate::view) fn fence(line: &str) -> (u8, usize, &str) {
    let line = unindent(line);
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
