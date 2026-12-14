use ion_core::{ActiveTool, LiveTail};

use super::{
    markdown::{
        self,
        cut::{Block, Line, MarkdownCut, fence, independent, inside, opening},
    },
    row::{Row, Rows},
    style::{BORDER, CODE, DIM, THINK},
};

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
            held_prose(out, src, at, w, has_stable);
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

fn held_prose(out: &mut Rows, src: &str, at: usize, w: u16, has_stable: bool) {
    // An appended scalar can change the final grapheme's width and the
    // preceding word break. Reflow both rows, keeping their incoming gap.
    let keep = out.rows.len().saturating_sub(2);
    let (start, incoming) = if keep > 0 && out.starts[keep] > at {
        let row = &out.rows[keep];
        (out.starts[keep], Some((row.wrap, row.continuation)))
    } else {
        (at, None)
    };
    out.rows.truncate(if incoming.is_some() { keep } else { 0 });
    out.starts.truncate(out.rows.len());
    if start == src.len() {
        return;
    }
    if incoming.is_none()
        && has_stable
        && src[..at]
            .lines()
            .next_back()
            .is_some_and(|line| line.trim().is_empty())
    {
        out.push(Row::default(), at.saturating_sub(1));
    }
    let empty = Row::default();
    out.wrap(
        &[crate::Span::new(&src[start..], Default::default())],
        |_, off| start + off,
        (&empty, &empty),
        w,
        true,
    );
    if let Some((wrap, continuation)) = incoming {
        out.rows[keep].wrap = wrap;
        out.rows[keep].continuation = continuation;
    }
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
    tail: (usize, usize),
    line: Option<Line>,
    references: bool,
    open_definition: bool,
    #[cfg(test)]
    rendered: usize,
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
            if live.text[self.text_len..].contains('\n') {
                let stable = self.cut.advance(&live.text);
                if self.stable_len != stable {
                    self.held = Rows::default();
                    self.render(&live.text[..stable], w);
                }
            }
            self.fence.update(
                &mut self.held,
                &live.text,
                self.stable_len,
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

    fn render(&mut self, text: &str, w: u16) {
        let delta = &text[self.stable_len..];
        // Reference definitions can resolve links in already closed blocks.
        // Definitions emit no rows, but their title or an indented paragraph
        // continuation can arrive later. A blank line ends that dependency.
        let mut reparse = self.open_definition;
        for line in delta.lines() {
            if line.contains("]:") {
                self.references = true;
                self.open_definition = true;
                reparse = true;
            } else if line.trim().is_empty() {
                self.open_definition = false;
            }
        }
        let continuation = self.line.is_some() && self.line == independent(delta);
        let (base, rows) = if continuation {
            (self.stable_len, self.stable.rows.len())
        } else if reparse || self.references && text[self.tail.0..].contains('[') {
            (0, 0)
        } else {
            self.tail
        };
        self.stable.rows.truncate(rows);
        self.stable.starts.truncate(rows);
        let last = markdown::append(&mut self.stable, &text[base..], base, w, continuation);
        if !continuation {
            self.tail = last;
            self.line = independent(&text[last.0..]);
        }
        self.stable_len = text.len();
        #[cfg(test)]
        {
            self.rendered += text.len() - base;
        }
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
    fn streaming_block_boundaries_preserve_styles_and_offsets() {
        for src in [
            "intro\nsecond\n---\n\n*over\ntwo lines*\n\n# title\n> quote\ncontinued\n\nend\n",
            "- one\n- two\n  - sub\n\n  paragraph\n\nnext\n\n    code\n\n    more\n",
            "before\n\na | b\n--- | ---\na | b\n\nthen\n\n```rust\nlet x = 1;\n```\nafter\n",
            "[later]\n\nother\n\n[later]: https://example.org\n\nmore\n\n[later]\ncontinued\n",
            "[ref]: https://example.org\n    continuation\n\n",
            "[ref]:\n  https://example.org\n    continuation\n\n",
            "[x]: /first\n\n[x]: /second\n    continuation\n\n",
        ] {
            let mut live = LiveTail::default();
            let mut rows = LiveRows::default();
            for part in src.split_inclusive('\n') {
                live.text.push_str(part);
                rows.update(&live, 12, false, true);
                let prefix = &live.text[..rows.stable_len];
                let want = markdown::render(prefix, 12);
                assert_eq!(rows.stable.starts, want.starts, "{prefix:?}");
                assert_eq!(rows.stable.rows, want.rows, "{prefix:?}");
            }
        }
    }

    #[test]
    fn streaming_markdown_matches_one_shot_with_linear_render_work() {
        let mut live = LiveTail {
            text: "[ref]: https://example.org\n".into(),
            ..LiveTail::default()
        };
        let mut rows = LiveRows::default();
        for line in [
            "ordinary prose here\n",
            "- next bullet\n",
            "# Heading\n\n**bold** and α\n\n",
            "- one\n- two\n\nnext\n\n",
            "```\ncode\n```\n",
        ] {
            for _ in 0..1000 {
                for part in line.split_inclusive('\n') {
                    live.text.push_str(part);
                    rows.update(&live, 18, false, true);
                }
            }
            let want = markdown::render(&live.text, 18);
            assert_eq!(rows.stable.starts, want.starts);
            assert_eq!(rows.stable.rows, want.rows);
            assert!(rows.rendered <= 6 * live.text.len(), "{}", rows.rendered);
        }
    }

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
    fn streaming_prose_reuses_completed_rows() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail {
            text: "ordinary words ".repeat(100),
            ..LiveTail::default()
        };
        rows.update(&live, 40, false, true);
        let first = rows.held.rows[0].spans[0].text.as_ptr();
        live.text.push_str("next word");
        rows.update(&live, 40, false, true);
        assert_eq!(rows.held.rows[0].spans[0].text.as_ptr(), first);
    }

    #[test]
    fn streaming_prose_preserves_wrap_boundaries() {
        for w in [1, 3, 9, 20] {
            let mut rows = LiveRows::default();
            let mut live = LiveTail::default();
            let src = concat!(
                "intro\n\nlong words     more\ttext 👩🏽‍💻 and e\u{301}   ending\r\n",
                "a | b\n--- | ---\n1 | 2\n3 | 4\n\n```rs\nfn a() {}\n```\nmore words here",
            );
            for ch in src.chars() {
                live.text.push(ch);
                rows.update(&live, w, false, true);
                let mut want = LiveRows::default();
                want.update(&live, w, false, false);
                assert_eq!(rows.held.starts, want.held.starts, "{w}: {:?}", live.text);
                assert_eq!(rows.held.rows, want.held.rows, "{w}: {:?}", live.text);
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
