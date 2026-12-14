use ion_core::{ActiveTool, LiveTail};

use super::{
    markdown,
    row::{Row, Rows},
    style::{BORDER, CODE, DIM, THINK},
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
        containers: Vec<Container>,
    },
}

#[derive(Clone, Copy)]
enum Container {
    Quote,
    List(usize),
}

impl MarkdownCut {
    pub(super) fn advance(&mut self, text: &str) -> usize {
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

fn opening(mut line: &str) -> (&str, Vec<Container>) {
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

fn inside<'a>(mut line: &'a str, containers: &[Container]) -> Option<&'a str> {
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

fn fence(line: &str) -> (u8, usize, &str) {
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

#[derive(Default)]
struct FencePrefix {
    syntax: Option<markdown::Syntax>,
    body: usize,
    end: usize,
    rows: usize,
}

impl FencePrefix {
    fn update(
        &mut self,
        out: &mut Rows,
        src: &str,
        at: usize,
        block: &Block,
        w: u16,
        has_stable: bool,
    ) {
        let Block::Fence {
            mark,
            body,
            containers,
            ..
        } = block
        else {
            *self = Self::default();
            *out = held_prose(src, at, w, has_stable);
            return;
        };
        let rail = Row::plain("│ ", BORDER);
        let bytes = src.len() - at;
        if self.body != *body || self.syntax.is_some() && markdown::Syntax::oversized(bytes) {
            *self = Self {
                syntax: None,
                body: *body,
                end: *body,
                rows: 0,
            };
            *out = Rows::default();
            if let Some(lang) = fence(opening(&src[at..*body]).0)
                .2
                .split_whitespace()
                .next()
            {
                self.syntax = markdown::Syntax::new(lang, bytes);
                out.literal(lang, CODE, &rail, &rail, w, at);
            }
        } else {
            out.rows.truncate(self.rows);
            out.starts.truncate(self.rows);
        }
        let needs_lead = has_stable && self.rows == 0;
        let mut keep = out.rows.len();
        let mut start = self.end;
        for line in src[start..].split_inclusive('\n') {
            let content = inside(line, containers).unwrap_or(line);
            let (c, _, rest) = fence(content);
            // A closing line is not code, even while its fence marker is still arriving.
            if line.ends_with('\n') || c != *mark || !rest.is_empty() {
                let text = content.strip_suffix('\n').unwrap_or(content);
                let text = text.strip_suffix('\r').unwrap_or(text);
                let pos = start + line.len() - content.len();
                if let Some(mut syntax) = self.syntax.clone()
                    && !text.is_empty()
                {
                    let mut runs = Vec::new();
                    let mut offsets = Vec::new();
                    syntax.line(text, pos..pos + text.len(), &mut runs, &mut offsets);
                    out.wrap(
                        &runs,
                        |i, off| offsets[i].start + off,
                        (&rail, &rail),
                        w,
                        false,
                    );
                    // The unfinished line will be lexed again on the next delta.
                    if line.ends_with('\n') {
                        self.syntax = Some(syntax);
                    }
                } else {
                    out.literal(text, Default::default(), &rail, &rail, w, pos);
                }
            }
            start += line.len();
            if line.ends_with('\n') {
                self.end = start;
                keep = out.rows.len();
            }
        }
        if needs_lead && !out.rows.is_empty() {
            out.rows.insert(0, Row::default());
            out.starts.insert(0, at.saturating_sub(1));
            keep += usize::from(keep != 0);
        }
        self.rows = keep;
    }
}

fn held_prose(src: &str, at: usize, w: u16, has_stable: bool) -> Rows {
    let mut out = Rows::default();
    let text = &src[at..];
    if !text.is_empty() {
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
    fence: FencePrefix,
    reasoning: Rows,
    reason_end: usize,
    reason_rows: usize,
    tools: Vec<ActiveTool>,
    tool_rows: Vec<Row>,
    tool_search: Vec<Row>,
    lead: Option<Row>,
}

impl LiveRows {
    pub fn update(&mut self, live: &LiveTail, w: u16, thinking: bool, append: bool) -> bool {
        let mut changed = false;
        if !append || self.geometry != (w, thinking) {
            changed = self.has_content();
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
            self.fence.update(
                &mut self.held,
                &live.text,
                stable,
                &self.cut.block,
                w,
                !self.stable.rows.is_empty(),
            );
            self.text_len = live.text.len();
            changed = true;
        }
        if thinking && self.reasoning_len != live.reasoning.len() {
            let rows = &mut self.reasoning;
            rows.rows.truncate(self.reason_rows);
            rows.starts.truncate(self.reason_rows);
            let rail = Row::plain("  │ ", BORDER);
            let text = &live.reasoning[self.reason_end..];
            rows.literal(text, THINK, &rail, &rail, w, self.reason_end);
            if let Some(end) = text.rfind('\n') {
                // The final row belongs to the mutable suffix even after a trailing newline.
                self.reason_end += end + 1;
                self.reason_rows = self.reason_rows
                    + rows.starts[self.reason_rows..].partition_point(|&at| at < self.reason_end);
            }
            self.reasoning_len = live.reasoning.len();
            changed = true;
        }
        if self.tools != live.active_tools {
            self.tools.clone_from(&live.active_tools);
            self.tool_rows.clear();
            self.tool_search.clear();
            const LIMIT: usize = 32;
            'tools: for tool in &self.tools {
                let end = tool.label.floor_char_boundary(256);
                let suffix = if end == tool.label.len() { "" } else { "…" };
                let text = format!("Tool · {}{suffix}", &tool.label[..end]);
                let label = Row::plain(text, DIM);
                let mut rows = vec![(label.clipped(w), label)];
                if !tool.output.is_empty() {
                    let mut recent: Vec<_> = tool
                        .output
                        .trim_end_matches('\n')
                        .rsplit('\n')
                        .take(3)
                        .collect();
                    recent.reverse();
                    rows.extend(recent.into_iter().map(|line| {
                        let row = Row::plain(format!("  │ {line}"), DIM).clipped(w);
                        (row.clone(), row)
                    }));
                }
                for (row, search) in rows {
                    if self.tool_rows.len() == LIMIT {
                        self.tool_rows.push(Row::plain("…", DIM));
                        self.tool_search.push(Row::plain("…", DIM));
                        break 'tools;
                    }
                    self.tool_rows.push(row);
                    self.tool_search.push(search);
                }
            }
            changed = true;
        }
        changed
    }

    pub fn has_content(&self) -> bool {
        !self.tool_rows.is_empty()
            || !self.reasoning.rows.is_empty()
            || !self.stable.rows.is_empty()
            || !self.held.rows.is_empty()
    }

    pub fn set_lead(&mut self, lead: bool) {
        self.lead = lead.then(Row::default);
    }

    pub(super) fn has_lead(&self) -> bool {
        self.lead.is_some()
    }

    pub(super) fn offset(&self, row: usize) -> Option<(LiveOffset, usize)> {
        let mut row = row.checked_sub(usize::from(self.has_lead()))?;
        for (starts, offset) in [
            (
                &self.reasoning.starts,
                LiveOffset::Reasoning as fn(usize) -> LiveOffset,
            ),
            (&self.stable.starts, LiveOffset::Text),
            (&self.held.starts, LiveOffset::Text),
        ] {
            if let Some(&at) = starts.get(row) {
                let first = starts.partition_point(|&start| start < at);
                return Some((offset(at), row - first));
            }
            row -= starts.len();
        }
        None
    }

    pub fn has_single_tool_output(&self) -> bool {
        matches!(self.tools.as_slice(), [tool] if !tool.output.is_empty())
    }

    pub fn is_tool_row(&self, row: usize) -> bool {
        let [body @ .., tools] = self.slices();
        let start = body.iter().map(|rows| rows.len()).sum::<usize>();
        (start..start + tools.len()).contains(&row)
    }

    pub fn search_slices(&self) -> [&[Row]; 5] {
        // A match in the clipped part of a label still anchors its single visible row.
        let mut rows = self.slices();
        rows[4] = &self.tool_search;
        rows
    }

    pub fn slices(&self) -> [&[Row]; 5] {
        [
            self.lead.as_slice(),
            &self.reasoning.rows,
            &self.stable.rows,
            &self.held.rows,
            &self.tool_rows,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_tool_label_clips_to_one_row() {
        let live = LiveTail {
            active_tools: vec![ion_core::ActiveTool::new(
                "bash: git commit -m long-message",
            )],
            ..LiveTail::default()
        };
        let mut rows = LiveRows::default();
        rows.update(&live, 17, false, false);
        assert_eq!(rows.tool_rows.len(), 1);
        assert_eq!(rows.tool_rows[0].text(), "Tool · bash: git…");
    }

    #[test]
    fn append_wrap_matches_one_shot_across_resize_close_and_reset() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail::default();
        for (text, reason, w, append) in [
            ("Intro\n\n> ```rust\r\n> α\t 👩", "αβγ\r", 8, true),
            (
                "🏽‍💻\r\n> \n> **literal**\n> ``",
                "\n\nA tab\t and a wrap\n",
                8,
                true,
            ),
            ("", "", 14, true),
            ("`", "last e", 14, true),
            ("\n", "\u{301}\n", 14, true),
            ("```\nnew\nunfinished", "replacement", 14, false),
            ("\n", "\nmore", 14, true),
            ("", "", 3, true),
            ("", "", 3, false),
        ] {
            if !append {
                live = LiveTail::default();
            }
            live.text.push_str(text);
            live.reasoning.push_str(reason);
            rows.update(&live, w, true, append);
            let mut want = LiveRows::default();
            want.update(&live, w, true, false);
            assert_eq!(rows.slices(), want.slices());
            assert_eq!(rows.stable.starts, want.stable.starts);
            assert_eq!(rows.held.starts, want.held.starts);
            let rail = Row::plain("  │ ", BORDER);
            let mut reason = Rows::default();
            if !live.reasoning.is_empty() {
                reason.literal(&live.reasoning, THINK, &rail, &rail, w, 0);
            }
            assert_eq!(rows.reasoning.rows, reason.rows);
            assert_eq!(rows.reasoning.starts, reason.starts);
            if live.text.ends_with("```\n") {
                assert_eq!(rows.stable.rows, markdown::render(&live.text, w).rows);
            }
        }
    }

    #[test]
    fn partial_fence_keeps_only_completed_line_state() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail::default();
        for delta in ["```rs\nlet a = 1; /*", " note\nend */ let", " b = 2;\n"] {
            live.text.push_str(delta);
            rows.update(&live, 14, false, true);
            let want = markdown::render(&live.text, 14);
            assert_eq!(rows.held.rows, want.rows);
            assert_eq!(rows.held.starts, want.starts);
        }
    }

    #[test]
    fn trailing_table_row_anchors_at_the_end_of_the_live_text() {
        let mut rows = LiveRows::default();
        let live = LiveTail {
            text: "Intro\n\na | b\n--- | ---\nα | β\n".into(),
            ..LiveTail::default()
        };
        for w in [40, 5] {
            rows.update(&live, w, false, true);
            let last = rows.slices().iter().map(|s| s.len()).sum::<usize>() - 1;
            assert_eq!(
                rows.offset(last),
                Some((LiveOffset::Text(live.text.len()), 0))
            );
        }
    }

    #[test]
    fn completed_fence_and_reasoning_rows_survive_append() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail {
            text: "```\nfirst complete line\nsecond".into(),
            reasoning: "first complete line\nsecond".into(),
            ..LiveTail::default()
        };
        rows.update(&live, 80, true, false);
        let first = |rows: &LiveRows| {
            [
                rows.held.rows[0].spans[1].text.as_ptr(),
                rows.reasoning.rows[0].spans[1].text.as_ptr(),
            ]
        };
        let old = first(&rows);
        live.text.push_str(" line\nnext");
        live.reasoning.push_str(" line\nnext");
        rows.update(&live, 80, true, true);
        assert_eq!(first(&rows), old);
    }
}
