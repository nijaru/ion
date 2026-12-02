//! Width-dependent layout and reading positions for the typed transcript.
pub(super) mod activity;

use crate::{
    display_text::{
        Component, Field, MappedLine, Origin, SourceKind, Wrapping, fit_line, wrap_mapped,
    },
    presentation_style::{Role, Theme},
    tool_output::{RecordedExit, RenderOptions},
};
use ion_core::{TranscriptItem, TranscriptMessage, TranscriptPart, UserShellActivity};
use ratatui::{
    style::Style,
    text::{Line, Span},
};

#[cfg(test)]
use ion_core::TranscriptProjection;
#[cfg(test)]
use ratatui::style::Modifier;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ThinkingVisibility {
    #[default]
    Hidden,
    Visible,
}

impl ThinkingVisibility {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Hidden => "Hidden",
            Self::Visible => "Shown",
        }
    }
}

/// Disposable source-to-row map. Activity ranges refer to the frozen group
/// slice being laid out; they are not action identities or a client journal.
pub(super) struct ActivityRow {
    pub source: std::ops::Range<usize>,
    pub row: usize,
    pub priority: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContentRoot {
    Block,
    Part(usize),
    Thinking(ion_core::TranscriptSource),
    Activity(ion_core::TranscriptActivityIdentity),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextPoint {
    Raw(usize),
    Component {
        component: Component,
        byte: usize,
    },
    Node(usize),
    Expansion {
        source: SourceKind,
        byte: usize,
        offset: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReadingPoint {
    pub root: ContentRoot,
    pub point: TextPoint,
}

impl ReadingPoint {
    fn from_origin(root: ContentRoot, origin: &Origin) -> Self {
        Self {
            root,
            point: match origin {
                Origin::Raw(range) => TextPoint::Raw(range.start),
                Origin::Component { component, bytes } => TextPoint::Component {
                    component: *component,
                    byte: bytes.start,
                },
                Origin::Node(node) => TextPoint::Node(*node),
                Origin::Expansion {
                    source,
                    bytes,
                    offset,
                } => TextPoint::Expansion {
                    source: *source,
                    byte: bytes.start,
                    offset: offset.start,
                },
            },
        }
    }
}

mod search;
pub(super) use search::find;

#[derive(Default)]
pub(super) struct BlockLayout {
    pub rows: Vec<Line<'static>>,
    pub provenance: Vec<Vec<(ContentRoot, Origin)>>,
    pub activities: Vec<ActivityRow>,
    search: Option<Box<search::Scan>>,
}

impl BlockLayout {
    pub fn literal(text: &str, width: usize) -> Self {
        let mut block = Self::default();
        block.append_literal("", text, width);
        block
    }

    pub fn append_literal(&mut self, prefix: &str, text: &str, width: usize) {
        self.extend(
            ContentRoot::Block,
            wrap_mapped(
                prefix,
                prefix,
                MappedLine::raw(Line::from(Span::raw(text.to_owned())), 0..text.len()),
                width,
                Wrapping::Literal,
            ),
        );
    }

    pub fn mapped(source: MappedLine, width: usize) -> Self {
        let mut block = Self::default();
        block.extend(
            ContentRoot::Block,
            wrap_mapped("", "", source, width, Wrapping::Literal),
        );
        block
    }

    fn extend(&mut self, root: ContentRoot, rows: Vec<MappedLine>) {
        for row in rows {
            assert!(!row.map.is_empty(), "rendered rows have source provenance");
            if let Some(search) = &mut self.search {
                search.row(root, &row);
            }
            let mut origins: Vec<(ContentRoot, Origin)> = Vec::new();
            for mapping in row.map {
                match (origins.last_mut(), mapping.origin) {
                    (Some((_, Origin::Raw(previous))), Origin::Raw(next))
                        if previous.end == next.start =>
                    {
                        previous.end = next.end
                    }
                    (
                        Some((_, Origin::Component { component, bytes })),
                        Origin::Component {
                            component: next_component,
                            bytes: next,
                        },
                    ) if *component == next_component && bytes.end == next.start => {
                        bytes.end = next.end
                    }
                    (Some((_, previous)), next) if *previous == next => {}
                    (_, origin) => origins.push((root, origin)),
                }
            }
            self.provenance.push(origins);
            self.rows.push(row.line);
        }
    }

    pub fn reading_point(&self, row: usize) -> ReadingPoint {
        let provenance = &self.provenance[row];
        let (root, origin) = provenance
            .iter()
            .find(|(_, origin)| !matches!(origin, Origin::Node(_)))
            .or_else(|| provenance.first())
            .expect("every measured row has provenance");
        ReadingPoint::from_origin(*root, origin)
    }

    pub fn locate(&self, point: ReadingPoint) -> Option<usize> {
        // Projection can hide a part or fold multiple activities. Prefer the
        // actual byte's row; otherwise use the closest visible syntax boundary
        // in that root. The retained point is not rewritten by this projection.
        self.provenance
            .iter()
            .enumerate()
            .flat_map(|(row, origins)| {
                origins.iter().filter_map(move |(root, origin)| {
                    if *root != point.root {
                        return None;
                    }
                    let distance = |byte: usize, range: &std::ops::Range<usize>| {
                        if range.contains(&byte) || (range.is_empty() && range.start == byte) {
                            0
                        } else {
                            byte.abs_diff(range.start)
                                .min(byte.abs_diff(range.end.saturating_sub(1)))
                                .saturating_add(1)
                        }
                    };
                    if let (TextPoint::Node(byte), Origin::Node(node)) = (point.point, origin) {
                        return Some((distance(byte, &(*node..*node)), 0, row));
                    }
                    let (source, byte, expansion) = match point.point {
                        TextPoint::Raw(byte) => (SourceKind::Raw, byte, None),
                        TextPoint::Component { component, byte } => {
                            (SourceKind::Component(component), byte, None)
                        }
                        TextPoint::Expansion {
                            source,
                            byte,
                            offset,
                        } => (source, byte, Some(offset)),
                        TextPoint::Node(_) => return None,
                    };
                    let (actual, bytes, offset) = match origin {
                        Origin::Raw(bytes) => (SourceKind::Raw, bytes, None),
                        Origin::Component { component, bytes } => {
                            (SourceKind::Component(*component), bytes, None)
                        }
                        Origin::Expansion {
                            source,
                            bytes,
                            offset,
                        } => (*source, bytes, Some(offset)),
                        Origin::Node(_) => return None,
                    };
                    if source != actual {
                        return None;
                    }
                    let interior = expansion.map_or(0, |point| {
                        offset.map_or(usize::MAX, |range| distance(point, range))
                    });
                    Some((distance(byte, bytes), interior, row))
                })
            })
            .min()
            .map(|(_, _, row)| row)
            // A disclosure may hide an entire field while its occurrence stays
            // visible. Project to that root's boundary, never another field's
            // byte offset. ConversationView retains the original hidden point.
            .or_else(|| {
                self.provenance
                    .iter()
                    .position(|origins| origins.iter().any(|(root, _)| *root == point.root))
            })
    }
}
pub(super) fn layout(
    item: &TranscriptItem,
    width: usize,
    detail: &RenderOptions<'_>,
) -> BlockLayout {
    layout_with(item, width, detail, BlockLayout::default())
}

fn layout_with(
    item: &TranscriptItem,
    width: usize,
    detail: &RenderOptions<'_>,
    mut block: BlockLayout,
) -> BlockLayout {
    if hidden_thinking(item, detail.thinking) {
        return block;
    }
    match item {
        TranscriptItem::Oversized { source } => {
            block.append_literal("", &oversized_text(*source), width);
        }
        TranscriptItem::TurnTermination { turn, reason, .. } => {
            block.extend(
                ContentRoot::Block,
                wrap_mapped(
                    "",
                    "",
                    MappedLine::component(
                        Line::from(Span::raw(turn_termination_text(*turn, reason)))
                            .style(detail.theme.style(Role::Secondary)),
                        Component::Generated(0),
                        0,
                    ),
                    width,
                    Wrapping::Literal,
                ),
            );
        }
        TranscriptItem::Readiness { turn, notices, .. } => {
            block.extend(
                ContentRoot::Block,
                render_readiness(*turn, notices, width, detail.theme),
            );
        }
        TranscriptItem::User(message) => {
            render_message_layout(&mut block, message, true, width, detail)
        }
        TranscriptItem::Assistant(message) => {
            render_message_layout(&mut block, message, false, width, detail)
        }
        TranscriptItem::ActivityGroup(group) => {
            activity::render_group(&mut block, group, width, detail)
        }
        TranscriptItem::UserShell(shell) => {
            block.extend(ContentRoot::Block, render_shell(shell, width, detail))
        }
    }
    assert_eq!(
        block.rows.len(),
        block.provenance.len(),
        "layout and provenance are one measurement"
    );
    while block.rows.last().is_some_and(|row| row.width() == 0) {
        block.rows.pop();
        block.provenance.pop();
    }
    block
}
#[cfg(test)]
pub fn rows(
    items: &[TranscriptItem],
    width: usize,
    detail: &RenderOptions<'_>,
) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    for item in items {
        let block = layout(item, width.max(1), detail);
        if block.rows.is_empty() {
            continue;
        }
        if rows.last().is_some_and(|row: &Line<'_>| row.width() > 0) {
            rows.push(Line::default());
        }
        rows.extend(block.rows);
    }
    rows
}

pub(super) fn oversized_text(source: ion_core::TranscriptSource) -> String {
    format!(
        "History entry {} exceeds the page limit · open inspector or /export",
        source.entry
    )
}

pub(super) fn turn_termination_text(turn: u64, reason: &ion_core::TurnTermination) -> String {
    match reason {
        ion_core::TurnTermination::Cancelled => format!("Turn {turn} stopped"),
        ion_core::TurnTermination::Interrupted => format!("Turn {turn} interrupted"),
        ion_core::TurnTermination::Failed(cause) => {
            format!("Turn {turn} failed · {}", clean_inline(cause))
        }
    }
}

pub(super) fn readiness_text(turn: u64, notices: &[ion_core::CompletionNotice]) -> String {
    let mut text = format!(
        "Managed-work readiness · Turn {turn} · not a user instruction; reports not acknowledged"
    );
    for notice in notices {
        use std::fmt::Write;
        match notice {
            ion_core::CompletionNotice::Subagent {
                source_session,
                run,
                child_session,
            } => {
                write!(
                    text,
                    "\nSource {source_session} · run {run} · child {child_session}"
                )
            }
            ion_core::CompletionNotice::Process {
                source_session,
                process,
                exit,
                supervision_failed,
            } => {
                let quality = if *supervision_failed {
                    " · supervision failed"
                } else {
                    ""
                };
                write!(
                    text,
                    "\nSource {source_session} · process {process} · {exit}{quality}"
                )
            }
        }
        .expect("String write");
    }
    text
}
fn render_readiness(
    turn: u64,
    notices: &[ion_core::CompletionNotice],
    width: usize,
    theme: &Theme,
) -> Vec<MappedLine> {
    wrap_mapped(
        "",
        "",
        MappedLine::component(
            Line::from(Span::raw(readiness_text(turn, notices)))
                .style(theme.style(Role::Secondary)),
            Component::Readiness,
            0,
        ),
        width,
        Wrapping::Literal,
    )
}

fn hidden_thinking(item: &TranscriptItem, thinking: ThinkingVisibility) -> bool {
    thinking == ThinkingVisibility::Hidden
        && matches!(item, TranscriptItem::Assistant(message) if message.parts.iter().all(|part| matches!(part, TranscriptPart::Thinking(_))))
}

#[cfg(test)]
fn window_rows(
    items: &[TranscriptItem],
    width: usize,
    budget: usize,
    detail: &RenderOptions<'_>,
) -> Vec<Line<'static>> {
    crate::terminal_client::measured_window_fixture(items, width, budget, detail)
}

#[cfg(test)]
fn render_message(
    rows: &mut Vec<Line<'static>>,
    message: &TranscriptMessage,
    user: bool,
    width: usize,
    detail: &RenderOptions<'_>,
) {
    let mut block = BlockLayout::default();
    render_message_layout(&mut block, message, user, width, detail);
    rows.extend(block.rows);
}

fn render_message_layout(
    block: &mut BlockLayout,
    message: &TranscriptMessage,
    user: bool,
    width: usize,
    detail: &RenderOptions<'_>,
) {
    let rail = user && width > 2;
    let content_width = if rail { width - 2 } else { width };
    let start = block.rows.len();
    for (index, part) in message.parts.iter().enumerate() {
        let root = ContentRoot::Part(index);
        let prefix = if user && message.steering {
            if index == 0 { "↳ " } else { "  " }
        } else {
            ""
        };
        match part {
            TranscriptPart::Thinking(text)
                if user || detail.thinking == ThinkingVisibility::Visible =>
            {
                block.extend(
                    root,
                    vec![MappedLine::generated(
                        Line::styled(
                            fit_line("Thinking", content_width),
                            detail.theme.style(Role::Secondary),
                        ),
                        0,
                    )],
                );
                block.extend(
                    root,
                    wrap_mapped(
                        "  ",
                        "  ",
                        MappedLine::raw(
                            Line::from(Span::styled(
                                text.clone(),
                                if user {
                                    Style::default()
                                } else {
                                    detail.theme.style(Role::Secondary)
                                },
                            )),
                            0..text.len(),
                        ),
                        content_width,
                        if user {
                            Wrapping::Literal
                        } else {
                            Wrapping::Words
                        },
                    ),
                );
            }
            TranscriptPart::Thinking(_) => {}
            TranscriptPart::Text(text) if user => block.extend(
                root,
                wrap_mapped(
                    prefix,
                    if prefix.is_empty() { "" } else { "  " },
                    MappedLine::raw(Line::from(Span::raw(text.clone())), 0..text.len()),
                    content_width,
                    Wrapping::Words,
                ),
            ),
            TranscriptPart::Text(text) => block.extend(
                root,
                crate::markdown::render_mapped(text, content_width, detail.theme),
            ),
            TranscriptPart::Image { mime_type } => block.extend(
                root,
                wrap_mapped(
                    prefix,
                    if prefix.is_empty() { "" } else { "  " },
                    MappedLine::generated(
                        Line::from(Span::raw(format!("[image: {mime_type}]"))),
                        0,
                    ),
                    content_width,
                    Wrapping::Literal,
                ),
            ),
        }
    }
    if user {
        for row in &mut block.rows[start..] {
            row.style = detail
                .theme
                .style(Role::Text)
                .add_modifier(ratatui::style::Modifier::BOLD);
            if rail {
                row.spans
                    .insert(0, Span::styled("┃ ", detail.theme.style(Role::UserInput)));
            }
        }
    }
}

pub(super) fn source_thinking_layout(text: &str, width: usize) -> BlockLayout {
    let mut block = BlockLayout::default();
    source_thinking(&mut block, ContentRoot::Part(0), text, width);
    block
}

fn source_thinking(block: &mut BlockLayout, root: ContentRoot, text: &str, width: usize) {
    block.extend(
        root,
        wrap_mapped(
            "",
            "",
            MappedLine::component(Line::raw("Thinking"), Component::Generated(0), 0),
            width,
            Wrapping::Literal,
        ),
    );
    block.extend(
        root,
        wrap_mapped(
            "  ",
            "  ",
            MappedLine::raw(Line::from(Span::raw(text.to_owned())), 0..text.len()),
            width,
            Wrapping::Literal,
        ),
    );
}

/// Inspection keeps the original human-visible source, not the formatted view.
pub(super) fn source_message_layout(
    message: &TranscriptMessage,
    user: bool,
    width: usize,
) -> BlockLayout {
    let mut block = BlockLayout::default();
    for (index, part) in message.parts.iter().enumerate() {
        let root = ContentRoot::Part(index);
        let prefix = if !user {
            ""
        } else if index == 0 {
            if message.steering { "↳ " } else { "› " }
        } else {
            "  "
        };
        let continuation = if user { "  " } else { "" };
        let (prefix, continuation, source) = match part {
            TranscriptPart::Thinking(text) => {
                source_thinking(&mut block, root, text, width);
                continue;
            }
            TranscriptPart::Text(text) => (
                prefix,
                continuation,
                MappedLine::raw(Line::from(Span::raw(text.clone())), 0..text.len()),
            ),
            TranscriptPart::Image { mime_type } => (
                prefix,
                continuation,
                MappedLine::component(
                    Line::from(Span::raw(format!("[image: {mime_type}]"))),
                    Component::Generated(0),
                    0,
                ),
            ),
        };
        block.extend(
            root,
            wrap_mapped(prefix, continuation, source, width, Wrapping::Literal),
        );
    }
    block
}

fn render_shell(
    shell: &UserShellActivity,
    width: usize,
    detail: &RenderOptions<'_>,
) -> Vec<MappedLine> {
    let prefix = if shell.exclude_from_context {
        "› !!"
    } else {
        "› !"
    };
    let mut rows = wrap_mapped(
        prefix,
        "  ",
        MappedLine::component(
            Line::from(Span::raw(shell.command.clone())).style(detail.theme.style(Role::UserInput)),
            Component::Field(Field::Command),
            0,
        ),
        width,
        Wrapping::Literal,
    );
    let Some(ion_core::UserShellOutcome::Observed { output }) = &shell.outcome else {
        if shell.exclude_from_context {
            rows.extend(wrap_mapped(
                "",
                "",
                MappedLine::generated(Line::raw("  not shared with model"), 0),
                width,
                Wrapping::Literal,
            ));
        }
        rows.extend(wrap_mapped(
            "",
            "",
            MappedLine::generated(
                Line::styled(
                    ion_core::UserShellOutcome::unknown_notice(),
                    detail.theme.style(Role::Warning),
                ),
                0,
            ),
            width,
            Wrapping::Literal,
        ));
        return rows;
    };
    crate::tool_output::render_command(
        &mut rows,
        &output.value,
        "  ",
        width,
        &detail.for_user_shell(),
        if output.is_error { 4 } else { 15 },
        !output.is_error,
    );
    crate::tool_output::render_artifacts(&mut rows, &output.artifacts, "  ", width, detail);
    let value = &output.value;
    let mut state = match RecordedExit::from_value(value) {
        Some(RecordedExit::Signal(signal)) => format!("signal {signal}"),
        Some(RecordedExit::Code(code)) => format!("exit {code}"),
        Some(RecordedExit::Unavailable) => "exit unknown; inspect details".into(),
        None if output.is_error => "failed; inspect details".into(),
        None => "completed".into(),
    };
    if value["cancelled"].as_bool() == Some(true) {
        state.push_str(" · cancelled");
    }
    if value["timed_out"].as_bool() == Some(true) {
        state.push_str(" · timed out");
    }
    if shell.exclude_from_context {
        state.push_str(" · not shared with model");
    }
    let style = if output.is_error {
        detail.theme.style(Role::Error)
    } else {
        detail.theme.style(Role::Secondary)
    };
    rows.extend(wrap_mapped(
        "",
        "",
        MappedLine::generated(Line::styled(format!("  {state}"), style), 0),
        width,
        Wrapping::Literal,
    ));
    rows
}

fn clean_inline(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character == '\n' || character == '\r' || character == '\t' {
                ' '
            } else if character.is_control() {
                '�'
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
