use std::ops::Range;

use ion_session::{ActiveTool, LiveTail, OccurrenceId};

use super::{
    markdown::{
        self,
        cut::{Block, MarkdownCut, bullets, fence, inside, opening},
    },
    row::{Row, Rows, Wrap},
    style::{BORDER, CODE, DIM},
    tool::GroupRows,
};

const PREVIEW_LIMIT: usize = 8192;
const OUTPUT_ROWS: usize = 3;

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
            reflow(out, src, w, Preview::Prose { at, has_stable });
            return;
        };
        let mut rail = Row::default();
        if w > 2 {
            rail.push("│ ", BORDER);
        }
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
            // Keep the last two rows mutable for grapheme changes. A closing
            // marker can start after up to three spaces, so don't freeze those
            // alone on narrow screens. Newlines still checkpoint the full line.
            let keep = out.rows.len().saturating_sub(2);
            if self.syntax.is_none()
                && containers.is_empty()
                && keep > self.rows
                && out.starts[keep] > self.end + 3
                && !src[out.starts[keep]..].contains('\n')
            {
                let start = out.starts[keep];
                let incoming = (out.rows[keep].wrap, out.rows[keep].continuation);
                out.rows.truncate(keep);
                out.starts.truncate(keep);
                let tail = &src[start..];
                out.literal(
                    tail.strip_suffix('\r').unwrap_or(tail),
                    Default::default(),
                    &rail,
                    &rail,
                    w,
                    start,
                );
                (out.rows[keep].wrap, out.rows[keep].continuation) = incoming;
                return;
            }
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

enum Preview {
    Prose { at: usize, has_stable: bool },
    Reasoning,
}

fn reflow(out: &mut Rows, src: &str, w: u16, preview: Preview) {
    // Appending can change the final grapheme's width and the preceding
    // wrap, but never a completed hard line in literal reasoning.
    let (at, mutable) = match preview {
        Preview::Prose { at, .. } => (at, 2),
        Preview::Reasoning if out.rows.last().is_some_and(|r| r.wrap == Wrap::Break) => (0, 1),
        Preview::Reasoning => (0, 2),
    };
    let keep = out.rows.len().saturating_sub(mutable);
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
    match preview {
        Preview::Prose { has_stable, .. } => {
            if incoming.is_none()
                && has_stable
                && src[..at]
                    .lines()
                    .next_back()
                    .is_some_and(|line| line.trim().is_empty())
            {
                out.push(Row::default(), at.saturating_sub(1));
            }
            let indent = Row::default();
            out.wrap(
                &[crate::Span::new(&src[start..], Default::default())],
                |_, off| start + off,
                (&indent, &indent),
                w,
                true,
            );
        }
        Preview::Reasoning => {
            super::project::reasoning(out, &src[start..], w, start);
        }
    }
    if let Some((wrap, continuation)) = incoming {
        out.rows[keep].wrap = wrap;
        out.rows[keep].continuation = continuation;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LiveOffset {
    Reasoning(usize),
    Text(usize),
    // Like committed tool projections, source zero is the title and
    // output starts at byte one. Labels are not unique within a batch.
    Tool(OccurrenceId, usize),
}

// Drop entire offscreen slices before iterating any rows. This also handles
// windows crossing from stable Markdown into the speculative tail.
pub(super) fn window<const N: usize>(
    parts: [&[Row]; N],
    mut skip: usize,
) -> impl Iterator<Item = &Row> {
    parts.into_iter().flat_map(move |rows| {
        let n = skip.min(rows.len());
        skip -= n;
        &rows[n..]
    })
}

/// A bounded, non-scrollable view of the live tail. Held transcript rows
/// share cached layouts; only the open group needs owned rows.
#[derive(Default)]
pub(crate) struct LiveWindow {
    pub height: usize,
    group: Vec<Row>,
    // A single streaming tool can sit between completed siblings. Even an
    // empty range reserves space before the first output arrives.
    output: Option<Range<usize>>,
    pub(crate) batch_start: Option<usize>,
    pub(super) held: Vec<(std::sync::Arc<Rows>, usize)>,
    pub(crate) hold: Option<usize>,
    pub(crate) requests: Vec<super::artifact::Request>,
}

impl LiveWindow {
    // Reserve spare rows below the title so an inline dock anchored at the
    // bottom doesn't move the entire batch when output arrives or clears.
    pub(crate) fn padding(&self, cap: usize) -> usize {
        self.output
            .as_ref()
            .map_or(0, |rows| (OUTPUT_ROWS - rows.len()).min(cap - self.height))
    }

    pub(crate) fn batch_output(&self) -> Option<Range<usize>> {
        let offset = self.height - self.group.len();
        self.output
            .as_ref()
            .map(|rows| offset + rows.start..offset + rows.end)
    }

    pub(crate) fn trim_output(&mut self, shown: usize) {
        if let Some(rows) = &mut self.output {
            self.group.drain(rows.start..rows.end - shown);
            self.height -= rows.len() - shown;
            rows.end = rows.start + shown;
        }
    }
}

#[derive(Default)]
pub(crate) struct LiveRows {
    geometry: LiveGeometry,
    text_len: usize,
    reasoning_len: usize,
    cut: MarkdownCut,
    stable_len: usize,
    tail: markdown::OpenBlock,
    hard_break: bool,
    bullet: Option<char>,
    references: bool,
    open_definition: bool,
    #[cfg(test)]
    rendered: usize,
    stable: Rows,
    preview_from: Option<usize>,
    held: Rows,
    fence: FencePrefix,
    reasoning: Rows,
    gap: Option<Row>,
    tools: Vec<ActiveTool>,
    batch: Option<(ion_session::Seq, bool)>,
    operator: bool,
    tool_rows: Vec<Row>,
    outputs: Vec<Range<usize>>,
    tool_sources: Vec<Option<(OccurrenceId, usize)>>,
    compact_tool: Option<Row>,
    tool_search: Vec<Row>,
    lead: Option<Row>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) struct LiveGeometry {
    pub width: u16,
    pub thinking: bool,
    pub expanded: bool,
}

impl LiveRows {
    pub fn fits(&self, geometry: LiveGeometry) -> bool {
        self.geometry == geometry
    }

    #[cfg(test)]
    pub fn update(&mut self, live: &LiveTail, w: u16, thinking: bool, append: bool) -> bool {
        let geometry = LiveGeometry {
            width: w,
            thinking,
            expanded: false,
        };
        self.update_batch(live, geometry, append, None, None)
    }

    pub(crate) fn update_batch(
        &mut self,
        live: &LiveTail,
        geometry: LiveGeometry,
        append: bool,
        batch: Option<(&super::tool::OpenBatch, bool)>,
        operator: Option<ion_session::Seq>,
    ) -> bool {
        let LiveGeometry {
            width: w,
            thinking,
            expanded,
        } = geometry;
        let mut changed = false;
        if !append || !self.fits(geometry) {
            changed = self.first_group().is_some();
            *self = Self {
                geometry,
                ..Self::default()
            };
        }
        if self.text_len != live.text.len() {
            if live.text[self.text_len..].contains('\n') {
                let stable = self.cut.advance(&live.text);
                if self.stable_len != stable {
                    self.held = Rows::default();
                    let prefix = &live.text[..stable];
                    self.render(prefix, w);
                    // Determine escape parity once per completed line, not per delta.
                    let line = prefix.strip_suffix('\n').unwrap_or(prefix);
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    let slashes = line.len() - line.trim_end_matches('\\').len();
                    self.hard_break = line.ends_with("  ") || !slashes.is_multiple_of(2);
                }
            }
            self.preview(&live.text, w);
            self.text_len = live.text.len();
            changed = true;
        }
        if self.reasoning_len != live.reasoning.len() && (thinking || self.reasoning_len == 0) {
            if thinking {
                reflow(&mut self.reasoning, &live.reasoning, w, Preview::Reasoning);
            } else {
                self.reasoning.push(super::project::collapsed_thought(w), 0);
            }
            self.reasoning_len = live.reasoning.len();
            changed = true;
        }
        // A streaming label is not an execution identity. Join only progress
        // that belongs to this exact recorded assistant response.
        let batch = batch.filter(|(b, _)| {
            !live.active_tools.is_empty()
                && live.active_tools.iter().all(|t| {
                    t.occ
                        .is_some_and(|occ| occ.seq == b.seq && usize::from(occ.idx) < b.count)
                })
        });
        let key = batch.map(|(b, first)| (b.seq, first));
        let operator = matches!(live.active_tools.as_slice(), [tool]
            if tool.occ.is_some_and(|occ| Some(occ.seq) == operator));
        if self.tools != live.active_tools || self.batch != key || self.operator != operator {
            self.operator = operator;
            self.batch = key;
            self.tools.clone_from(&live.active_tools);
            self.tool_rows.clear();
            self.outputs.clear();
            self.tool_sources.clear();
            self.compact_tool = None;
            self.tool_search.clear();
            const LIMIT: usize = 32;
            let n = self.tools.len();
            let grouped = batch.filter(|_| !expanded);
            if let Some((group, true)) = grouped {
                let head = super::tool::group_head(&[], w, Some(group));
                self.tool_rows.push(head.clone());
                self.tool_sources.push(None);
                self.tool_search.push(head);
            }
            let mut tools: Vec<_> = self.tools.iter().collect();
            if batch.is_some() {
                tools.sort_by_key(|tool| tool.occ);
            }
            for (i, tool) in tools.into_iter().take(LIMIT).enumerate() {
                // Allow the whole target preview even at four bytes per scalar.
                let end = tool.label.floor_char_boundary(1024);
                let suffix = if end == tool.label.len() { "" } else { "…" };
                let text = &tool.label[..end];
                let (name, target) = text.split_once(": ").unwrap_or((text, ""));
                let branch = grouped.map(|(group, _)| {
                    tool.occ
                        .is_some_and(|occ| usize::from(occ.idx) + 1 == group.count)
                });
                let label = |branch| {
                    let mut row = match branch {
                        Some(last) => Row::plain(if last { "└ " } else { "├ " }, BORDER),
                        None => Row::plain("• ", super::style::ACCENT),
                    };
                    super::tool::name(&mut row, name, (!target.is_empty()).then_some(target));
                    row.push(suffix, DIM);
                    row
                };
                if i == 0 && branch.is_some() {
                    self.compact_tool = Some(super::tool::compact_title(&label(None), w));
                }
                if !operator {
                    let label = label(branch);
                    self.tool_rows.push(super::tool::compact_title(&label, w));
                    self.tool_sources.push(tool.occ.map(|occ| (occ, 0)));
                    self.tool_search.push(label);
                }
                // A child's progress alternates between tools and reasoning.
                // Keep that detail available only on explicit disclosure.
                if expanded || (n == 1 && name != "subagent") {
                    let start = self.tool_rows.len();
                    let output = tool.output.trim_end_matches('\n');
                    if output.is_empty() {
                        self.outputs.push(start..start);
                        continue;
                    }
                    let rail = super::tool::output_rail(w, branch, false);
                    let mut recent = Rows::default();
                    // Wrap the bounded live preview before selecting the tail:
                    // offsets must refer to the source, not the last three lines.
                    recent.wrap_selected(
                        &[crate::Span::new(output, DIM)],
                        |_, off| 1 + off,
                        (&rail, &rail),
                        w,
                        ion_tui::layout::BreakPolicy::Literal,
                        super::row::Window::Tail(OUTPUT_ROWS),
                    );
                    self.tool_sources.extend(
                        recent
                            .starts
                            .into_iter()
                            .map(|at| tool.occ.map(|occ| (occ, at))),
                    );
                    self.tool_search.extend_from_slice(&recent.rows);
                    self.tool_rows.extend(recent.rows);
                    self.outputs.push(start..self.tool_rows.len());
                }
            }
            if n > LIMIT {
                let prefix = if grouped.is_some() { "└ " } else { "• " };
                let more = Row::plain(format!("{prefix}… +{} more", n - LIMIT), DIM).clipped(w);
                self.tool_search.push(more.clone());
                self.tool_rows.push(more);
                self.tool_sources.push(None);
            }
            changed = true;
        }
        // The separator has no source bytes. Keep it out of both incremental
        // reflow buffers so an append cannot consume or duplicate it.
        self.gap = (!self.reasoning.rows.is_empty()
            && (self.visible() > 0 || !self.held.rows.is_empty() || !self.tool_rows.is_empty()))
        .then(Row::default);
        changed
    }

    fn preview(&mut self, text: &str, w: u16) {
        // An unfinished line can extend the previous list, quote or paragraph.
        // Repaint that block without advancing the completed-line checkpoint.
        // Bound the speculative parse for long unbroken output.
        let paragraph = self.tail.paragraph;
        if text.len() > self.stable_len
            && (matches!(self.cut.block, Block::Plain)
                || paragraph && matches!(self.cut.block, Block::Header(_)))
        {
            let delta = &text[self.stable_len..];
            if self.resume_paragraph(text, w, true) {
                return;
            }
            let reparse =
                self.open_definition || delta.len() <= PREVIEW_LIMIT && delta.contains("]:");
            let (base, rows, continuation) = self.checkpoint(text, reparse, PREVIEW_LIMIT);
            if text.len() - base <= PREVIEW_LIMIT {
                #[cfg(test)]
                {
                    self.rendered += text.len() - base;
                }
                self.preview_from = Some(rows);
                self.held.rows.clear();
                self.held.starts.clear();
                markdown::append(
                    &mut self.held,
                    &text[base..],
                    base,
                    w,
                    !continuation && rows != 0,
                );
                return;
            }
        }
        if self.preview_from.take().is_some() {
            self.held = Rows::default();
        }
        self.fence.update(
            &mut self.held,
            text,
            self.stable_len,
            &self.cut.block,
            w,
            !self.stable.rows.is_empty(),
        );
    }

    // Keep the original block checkpoint for syntax that changes earlier lines.
    // Once an unresolved inline construct exceeds the speculative budget, defer
    // its full reconciliation to the block boundary or committed projection.
    fn resume_paragraph(&mut self, text: &str, w: u16, preview: bool) -> bool {
        let base = self.stable_len;
        let delta = &text[base..];
        if !self.tail.paragraph
            || self.stable.rows.len() <= self.tail.rows
            || text.len() - self.tail.base <= PREVIEW_LIMIT
                && (self.tail.pending_inline || self.references && delta.contains('['))
        {
            return false;
        }
        let soft = !self.hard_break;
        let rows = self.stable.rows.len() - usize::from(soft);
        if preview && delta.len() > PREVIEW_LIMIT {
            if soft {
                self.literal_paragraph(text, w, rows);
            }
            return soft;
        }
        let out = if preview {
            self.held.rows.clear();
            self.held.starts.clear();
            if soft {
                self.held
                    .push(self.stable.rows[rows].clone(), self.stable.starts[rows]);
            }
            &mut self.held
        } else {
            &mut self.stable
        };
        #[cfg(test)]
        {
            self.rendered += delta.len();
        }
        let Some(pending) = markdown::continue_paragraph(out, delta, base, w, soft) else {
            if preview {
                self.held = Rows::default();
            }
            return false;
        };
        if preview {
            self.preview_from = Some(rows);
        } else {
            self.tail.pending_inline |= pending;
            self.stable_len = text.len();
        }
        true
    }

    // Seed the literal fallback once, then reflow only its mutable rows.
    fn literal_paragraph(&mut self, text: &str, w: u16, rows: usize) {
        let at = self.stable_len;
        let keep = self.held.rows.len().saturating_sub(2);
        if self.text_len.saturating_sub(at) > PREVIEW_LIMIT
            && keep > 0
            && self.held.starts[keep] > at
        {
            reflow(
                &mut self.held,
                text,
                w,
                Preview::Prose {
                    at,
                    has_stable: false,
                },
            );
            return;
        }
        self.preview_from = Some(rows);
        let last = &self.stable.rows[rows];
        let mut runs = last.spans.clone();
        runs.push(crate::Span::new(
            format!(" {}", &text[at..]),
            Default::default(),
        ));
        let indent = Row::default();
        self.held = Rows::default();
        self.held.wrap(
            &runs,
            |i, off| {
                if i == last.spans.len() {
                    at - 1 + off
                } else {
                    self.stable.starts[rows]
                }
            },
            (&indent, &indent),
            w,
            true,
        );
        self.held.rows[0].wrap = last.wrap;
        self.held.rows[0].continuation = last.continuation;
    }

    fn checkpoint(&self, text: &str, reparse: bool, limit: usize) -> (usize, usize, bool) {
        let delta = &text[self.stable_len..];
        if delta.len() <= limit && self.bullet.is_some() && self.bullet == bullets(delta) {
            return (self.stable_len, self.stable.rows.len(), true);
        }
        let (base, rows) = (self.tail.base, self.tail.rows);
        if reparse || self.references && text.len() - base <= limit && text[base..].contains('[') {
            return (0, 0, false);
        }
        (base, rows, false)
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
        if self.resume_paragraph(text, w, false) {
            return;
        }
        let (base, rows, continuation) = self.checkpoint(text, reparse, usize::MAX);
        self.stable.rows.truncate(rows);
        self.stable.starts.truncate(rows);
        let last = markdown::append(
            &mut self.stable,
            &text[base..],
            base,
            w,
            !continuation && rows != 0,
        );
        if !continuation {
            self.bullet = bullets(&text[last.base..]);
            self.tail = last;
        }
        self.stable_len = text.len();
        #[cfg(test)]
        {
            self.rendered += text.len() - base;
        }
    }

    fn visible(&self) -> usize {
        self.preview_from.unwrap_or(self.stable.rows.len())
    }

    pub(crate) fn first_group(&self) -> Option<super::ItemGroup> {
        if !self.reasoning.rows.is_empty() || self.visible() != 0 || !self.held.rows.is_empty() {
            Some(super::ItemGroup::Message)
        } else {
            (!self.tool_rows.is_empty()).then_some(if self.operator {
                super::ItemGroup::OperatorOutput
            } else {
                super::ItemGroup::Tool
            })
        }
    }

    pub fn set_lead(&mut self, lead: bool) -> bool {
        if self.has_lead() == lead {
            return false;
        }
        self.lead = lead.then(Row::default);
        true
    }

    pub(super) fn has_lead(&self) -> bool {
        self.lead.is_some()
    }

    pub(super) fn offset(&self, row: usize) -> Option<(LiveOffset, usize)> {
        let mut row = row.checked_sub(usize::from(self.has_lead()))?;
        let reasoning = &self.reasoning.starts;
        if let Some(&at) = reasoning.get(row) {
            return Some((
                LiveOffset::Reasoning(at),
                row - reasoning.partition_point(|&start| start < at),
            ));
        }
        row = row.checked_sub(reasoning.len() + self.gap.as_slice().len())?;
        for starts in [&self.stable.starts[..self.visible()], &self.held.starts] {
            if let Some(&at) = starts.get(row) {
                let first = starts.partition_point(|&start| start < at);
                return Some((LiveOffset::Text(at), row - first));
            }
            row -= starts.len();
        }
        let (occ, at) = (*self.tool_sources.get(row)?)?;
        // Committed titles share byte zero with the separator and, for
        // the first result of a batch, the group heading. Skip that chrome.
        let sub = if at == 0 {
            usize::from(self.has_lead())
                + usize::from(!self.geometry.expanded && matches!(self.batch, Some((_, true))))
        } else {
            0
        };
        Some((LiveOffset::Tool(occ, at), sub))
    }

    pub(super) fn row_at(&self, source: LiveOffset, sub: usize) -> Option<usize> {
        let lead = usize::from(self.has_lead());
        let reasoning = self.reasoning.starts.len() + usize::from(self.gap.is_some());
        let (base, starts, at) = match source {
            LiveOffset::Tool(occ, at) => {
                let base = self.len() - self.tool_height();
                // Output may be temporarily hidden by a parallel sibling.
                // Keep its original source even when only the title remains.
                return self
                    .tool_sources
                    .iter()
                    .enumerate()
                    .filter_map(|(i, source)| {
                        let (id, start) = (*source)?;
                        (id == occ).then_some((i, start))
                    })
                    .min_by_key(|&(_, start)| {
                        (at != 0 && start == 0, start > at, start.abs_diff(at))
                    })
                    .map(|(i, _)| base + i);
            }
            LiveOffset::Reasoning(at) => (lead, self.reasoning.starts.as_slice(), at),
            LiveOffset::Text(at) => {
                let stable = &self.stable.starts[..self.visible()];
                let held = self.held.starts.as_slice();
                if held.first().is_some_and(|&start| start <= at) || stable.is_empty() {
                    (lead + reasoning + stable.len(), held, at)
                } else {
                    (lead + reasoning, stable, at)
                }
            }
        };
        (!starts.is_empty()).then(|| base + super::row::row_at(starts, at, sub))
    }

    pub fn len(&self) -> usize {
        self.slices().iter().map(|rows| rows.len()).sum()
    }

    pub(super) fn continued_batch(&self) -> Option<ion_session::Seq> {
        self.batch.filter(|(_, first)| !first).map(|(seq, _)| seq)
    }

    pub fn window(&self, cap: usize, completed: impl FnOnce(usize) -> GroupRows) -> LiveWindow {
        // Budget titles and completed branches before optional output. Share
        // spare rows newest-line first across the disclosed tools.
        let continued = self.continued_batch().is_some();
        let header = cap >= 2 && continued && !self.geometry.expanded;
        let titles = self.tool_height() - self.output_height();
        // On a short screen Ctrl+O must still disclose the running command.
        let disclose =
            self.geometry.expanded && self.tools.len() == 1 && self.tool_height() > titles;
        let room = cap
            .saturating_sub(titles + usize::from(disclose))
            .max(usize::from(header));
        let group = if room == 0 {
            GroupRows::default()
        } else {
            completed(room)
        };
        let completed = group.rows.len();
        let height = cap.min(completed + self.len());
        let mut plan = LiveWindow {
            height,
            ..LiveWindow::default()
        };
        if height == 1
            && let Some(label) = &self.compact_tool
        {
            plan.group.push(label.clone());
            return plan;
        }
        let mut rows = group.rows.into_iter();
        plan.group
            .extend(rows.by_ref().take(completed - group.indices.len()));
        let mut done = group.indices.into_iter().zip(rows).peekable();
        let room = cap - completed;
        let spare = room.saturating_sub(titles);
        for i in self.visible_tools(spare).take(room) {
            let idx = self.tool_sources[i]
                .filter(|_| continued)
                .map(|(occ, _)| occ.idx);
            while let Some((_, row)) = done.next_if(|(other, _)| idx.is_none_or(|idx| *other < idx))
            {
                plan.group.push(row);
            }
            plan.group.push(self.tool_rows[i].clone());
            if i == 0
                && completed != 0
                && !self.geometry.expanded
                && let [tail] = self.outputs.as_slice()
            {
                let start = plan.group.len();
                plan.output = Some(start..start + spare.min(tail.len()));
            }
        }
        plan.group.extend(done.map(|(_, row)| row));
        plan
    }

    fn visible_tools(&self, mut spare: usize) -> impl Iterator<Item = usize> {
        // Start with all output hidden. Reveal one more line per tool on
        // each pass so a long first tail can't displace later progress.
        let mut hidden = self.outputs.clone();
        for _ in 0..OUTPUT_ROWS {
            for rows in &mut hidden {
                if spare > 0 && rows.start < rows.end {
                    rows.end -= 1;
                    spare -= 1;
                }
            }
        }
        let end = self.tool_height();
        let mut start = 0;
        hidden
            .into_iter()
            .chain(std::iter::once(end..end))
            .flat_map(move |rows| {
                let visible = start..rows.start;
                start = rows.end;
                visible
            })
    }

    pub(super) fn output_height(&self) -> usize {
        self.outputs.iter().map(Range::len).sum()
    }

    pub fn tool_height(&self) -> usize {
        self.tool_rows.len()
    }

    // Keep the latest prose and reserve the tool label before its output tail.
    pub fn window_rows<'a>(&'a self, plan: &'a LiveWindow) -> impl Iterator<Item = &'a Row> {
        let held = plan
            .held
            .iter()
            .map(|(layout, skip)| layout.rows.len() - skip)
            .sum::<usize>();
        let [body @ .., _] = self.slices();
        let visible = plan.height - held - plan.group.len();
        let skip = self.len() - self.tool_height() - visible;
        plan.held
            .iter()
            .flat_map(|(layout, skip)| &layout.rows[*skip..])
            .chain(window(body, skip))
            .chain(&plan.group)
    }

    pub fn search_slices(&self) -> [&[Row]; 6] {
        // A match in the clipped part of a label still anchors its single visible row.
        let mut rows = self.slices();
        rows[5] = &self.tool_search;
        rows
    }

    pub fn slices(&self) -> [&[Row]; 6] {
        [
            self.lead.as_slice(),
            &self.reasoning.rows,
            self.gap.as_slice(),
            &self.stable.rows[..self.visible()],
            &self.held.rows,
            &self.tool_rows,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::style::THINK;

    #[test]
    fn assistant_text_uses_the_full_content_width() {
        let live = LiveTail {
            text: "alpha beta gamma".into(),
            active_tools: vec![ActiveTool::new("bash: pwd")],
            ..LiveTail::default()
        };
        let mut rows = LiveRows::default();
        rows.update(&live, 12, false, false);
        assert_eq!(rows.tool_rows[0].text(), "• Bash pwd");
        assert_eq!(rows.held.rows[0].text(), "alpha beta");
        assert_eq!(rows.held.rows[1].text(), "gamma");
        assert_eq!(rows.held.rows[1].content(), "gamma");
    }

    fn assistant_rows(text: &str, w: u16) -> Rows {
        let mut out = Rows::default();
        markdown::append(&mut out, text, 0, w, false);
        out
    }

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
                let want = assistant_rows(prefix, 12);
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
            let want = assistant_rows(&live.text, 18);
            assert_eq!(rows.stable.starts, want.starts);
            assert_eq!(rows.stable.rows, want.rows);
            assert!(rows.rendered <= 6 * live.text.len(), "{}", rows.rendered);
        }
    }

    #[test]
    fn formatted_bullets_stream_without_replaying_the_entire_list() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail::default();
        for i in 0..400 {
            for part in [
                "- **File",
                " changed**: ",
                &format!("`src/file_{i}.rs` — ok"),
                "\n",
            ] {
                live.text.push_str(part);
                rows.update(&live, 29, false, true);
            }
        }
        let want = assistant_rows(&live.text, 29);
        assert_eq!(rows.stable.rows, want.rows);
        assert_eq!(rows.stable.starts, want.starts);
        assert!(
            rows.rendered <= live.text.len() * 6,
            "{} rendered for {} bytes",
            rows.rendered,
            live.text.len()
        );
    }

    #[test]
    fn pending_tool_label_clips_to_one_row() {
        let live = LiveTail {
            active_tools: vec![ion_session::ActiveTool::new(
                "bash: git commit -m long-message",
            )],
            ..LiveTail::default()
        };
        let mut rows = LiveRows::default();
        rows.update(&live, 17, false, false);
        assert_eq!(rows.tool_rows.len(), 1);
        assert_eq!(rows.tool_rows[0].text(), "• Bash git commi…");
    }

    #[test]
    fn thinking_wraps_words_without_parsing_markdown() {
        let live = LiveTail {
            reasoning: "verify independent **calls**".into(),
            ..Default::default()
        };
        let mut rows = LiveRows::default();
        rows.update(&live, 14, true, false);
        assert_eq!(
            rows.reasoning
                .rows
                .iter()
                .map(Row::text)
                .collect::<Vec<_>>(),
            ["verify", "independent", "**calls**"]
        );
        assert_eq!(rows.reasoning.starts, [0, 7, 19]);
    }

    #[test]
    fn streaming_reasoning_matches_fresh_wrap_after_each_scalar() {
        let src = "word  👩🏽‍💻\tαβ e\u{301}  next\r\n\n🇺🇸終\rmore text ".repeat(3);
        let rail = Row::default();
        for w in [1, 4, 5, 6, 9, 20] {
            let mut rows = LiveRows::default();
            let mut live = LiveTail::default();
            for ch in src.chars() {
                live.reasoning.push(ch);
                rows.update(&live, w, true, true);
                let mut want = Rows::default();
                want.wrap(
                    &[crate::Span::new(&live.reasoning, THINK)],
                    |_, off| off,
                    (&rail, &rail),
                    w,
                    true,
                );
                assert_eq!(
                    rows.reasoning.starts, want.starts,
                    "{w}: {:?}",
                    live.reasoning
                );
                assert_eq!(rows.reasoning.rows, want.rows, "{w}: {:?}", live.reasoning);
            }
        }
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
            (" line\nnext", " line\nnext", 14, true),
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
            let rail = Row::default();
            let mut reason = Rows::default();
            if !live.reasoning.is_empty() {
                reason.wrap(
                    &[crate::Span::new(&live.reasoning, THINK)],
                    |_, off| off,
                    (&rail, &rail),
                    w,
                    true,
                );
            }
            assert_eq!(rows.reasoning.rows, reason.rows);
            assert_eq!(rows.reasoning.starts, reason.starts);
            if live.text.ends_with("```\n") {
                assert_eq!(rows.stable.rows, assistant_rows(&live.text, w).rows);
            }
        }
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
                assert_eq!(rows.slices(), want.slices(), "{w}: {:?}", live.text);
                for i in 0..rows.len() {
                    let (at, sub) = rows.offset(i).unwrap();
                    assert_eq!(
                        rows.row_at(at, sub),
                        Some(i),
                        "{w}, row {i}: {:?}",
                        live.text
                    );
                    assert_eq!(
                        rows.offset(i),
                        want.offset(i),
                        "{w}, row {i}: {:?}",
                        live.text
                    );
                }
            }
        }
    }

    #[test]
    fn soft_breaks_join_only_ordinary_paragraph_lines() {
        let src =
            "one\ntwo  \nthree\\\nfour\n\n> five\n> six\n\n- seven\n  eight\n\n```\nnine\nten\n```";
        let rows = assistant_rows(src, 80);
        assert_eq!(
            rows.rows.iter().map(Row::text).collect::<Vec<_>>(),
            [
                "one two",
                "three",
                "four",
                "",
                "│ five",
                "│ six",
                "",
                "• seven",
                "  eight",
                "",
                "│ nine",
                "│ ten",
            ]
        );
    }

    #[test]
    fn unfinished_markdown_keeps_its_style_and_wrap_at_commit() {
        for w in [9, 24, 80] {
            for text in [
                "[doc]: https://example.org\n\nSee [doc] here",
                "One short line\nAnother line with **emphasis**",
                "Wide 世界\\\\\n    indented **continuation**\n2. still prose",
                "The command\nuses a | between arguments\nand continues.",
                "A first line\nsecond line\nthird line\nmore text  \nhard break\nthen soft",
                "Before\n\nOne two\r\nthree four\nfive six\n---\n\n*seven\neight*",
                "- first\n- second **item**",
                "**Fixed** the `merge_ranges` bug",
                "Summary:\n\n- **Reproduced**: α 👩🏽‍💻\n- **Verified**: `tests` passed",
                "First\n\n1. step one\n2. step **two**",
                "Before\n\n> note with `code`\n> next",
                "## Heading\n\nFirst line\nSecond with a [link](https://example.org)",
            ] {
                let mut rows = LiveRows::default();
                let mut live = LiveTail::default();
                for ch in text.chars() {
                    live.text.push(ch);
                    rows.update(&live, w, false, true);
                    let starts: Vec<_> = rows.stable.starts[..rows.visible()]
                        .iter()
                        .chain(&rows.held.starts)
                        .copied()
                        .collect();
                    assert_eq!(
                        starts,
                        assistant_rows(&live.text, w).starts,
                        "{w}: {:?}",
                        live.text
                    );
                    let actual: Vec<_> = rows.slices().into_iter().flatten().cloned().collect();
                    assert_eq!(
                        actual,
                        assistant_rows(&live.text, w).rows,
                        "{w}: {:?}",
                        live.text
                    );
                }
            }
        }
    }

    #[test]
    fn a_large_open_paragraph_does_not_turn_its_last_soft_break_into_a_row() {
        let mut live = LiveTail {
            text: "A complete sentence, with **emphasis**.\n".repeat(220),
            ..Default::default()
        };
        let mut rows = LiveRows::default();
        rows.update(&live, 42, false, true);
        for ch in "Next line.".chars() {
            live.text.push(ch);
            rows.update(&live, 42, false, true);
            let want = assistant_rows(&live.text, 42);
            let actual: Vec<_> = rows.slices().into_iter().flatten().collect();
            assert_eq!(actual.last().copied(), want.rows.last());
            assert!(actual.into_iter().eq(&want.rows));
        }
    }

    #[test]
    fn formatted_unicode_paragraph_streams_with_linear_work() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail::default();
        for i in 0..1000 {
            for part in ["**Hé", "llo 世界**: ", "`src/lib.rs` — café!", "\n"] {
                live.text.push_str(part);
                rows.update(&live, 31, false, true);
                if i == 999 {
                    let want = assistant_rows(&live.text, 31);
                    assert!(rows.slices().into_iter().flatten().eq(&want.rows));
                    assert!(
                        rows.stable.starts[..rows.visible()]
                            .iter()
                            .chain(&rows.held.starts)
                            .eq(&want.starts)
                    );
                }
            }
        }
        assert!(
            rows.rendered < live.text.len() * 6,
            "{} bytes rendered",
            rows.rendered
        );
        live.text.push('\n');
        rows.update(&live, 31, false, true);
        let want = assistant_rows(&live.text, 31);
        assert_eq!(rows.stable.rows, want.rows);
        assert_eq!(rows.stable.starts, want.starts);
    }

    #[test]
    fn oversized_continuation_keeps_the_soft_break_and_reconciles_open_markup() {
        let mut rows = LiveRows::default();
        let mut live = LiveTail {
            text: "**αβ** with a soft break\n".into(),
            ..Default::default()
        };
        rows.update(&live, 37, false, true);
        live.text.push_str(&"café! ".repeat(1400));
        for delta in ["next", " and", " more"] {
            live.text.push_str(delta);
            rows.update(&live, 37, false, true);
            let want = assistant_rows(&live.text, 37);
            assert!(rows.slices().into_iter().flatten().eq(&want.rows));
            assert!(
                rows.stable.starts[..rows.visible()]
                    .iter()
                    .chain(&rows.held.starts)
                    .eq(&want.starts)
            );
        }
        for delta in ["\n*open\n", "    indented prose\n", "2. close*\n", "\n"] {
            live.text.push_str(delta);
            rows.update(&live, 37, false, true);
        }
        let want = assistant_rows(&live.text, 37);
        assert_eq!(rows.stable.rows, want.rows);
        assert_eq!(rows.stable.starts, want.starts);
    }

    #[test]
    fn long_unfinished_fence_matches_fresh_rows_and_offsets() {
        for size in [16384, 32768, 65536] {
            let mut rows = LiveRows::default();
            let mut live = LiveTail {
                text: "intro\n\n```\n".into(),
                ..LiveTail::default()
            };
            let chunk = "x".repeat(64);
            for _ in 0..size / 64 {
                live.text.push_str(&chunk);
                rows.update(&live, 80, false, true);
            }
            for delta in ["", "é", "\u{301}", " 猫", "\nmore", "\n```\n"] {
                live.text.push_str(delta);
                rows.update(&live, 80, false, true);
                let mut fresh = LiveRows::default();
                fresh.update(&live, 80, false, false);
                assert_eq!(rows.held.rows, fresh.held.rows);
                assert_eq!(rows.held.starts, fresh.held.starts);
                assert_eq!(rows.stable.rows, fresh.stable.rows);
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
            let want = assistant_rows(&live.text, 14);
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
}
