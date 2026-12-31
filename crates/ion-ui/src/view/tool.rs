use ion_session::{
    Item, ItemKind, ToolStatus,
    transcript::{ChildTool, ImageInfo},
};
use ion_tui::layout::BreakPolicy;

use crate::{
    Style,
    display::{clip, clip_left, clip_middle, width},
};

use super::{
    artifact::{Artifacts, Preview, Request, TAIL},
    row::{Row, Rows, Window},
    style::{ADD, BORDER, DIM, ERR, OK, REMOVE, WARN},
};

mod diff;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolDisplay {
    pub grouped: bool,
    pub inline_diffs: bool,
}

impl Default for ToolDisplay {
    fn default() -> Self {
        let ui = ion_harness::config::UiSettings::default();
        Self {
            grouped: ui.group_tools,
            inline_diffs: ui.inline_diffs,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Detail {
    Expanded,
    History,
    Preview,
    Inline(bool),
    Single { diffs: bool },
    Branch { last: bool, diffs: bool },
}

impl Detail {
    pub(super) fn expanded(self) -> bool {
        matches!(self, Self::Expanded | Self::History | Self::Preview)
    }

    pub(crate) fn request(self, item: &Item) -> Option<Request> {
        let ItemKind::Tool { tool, status, .. } = &item.kind else {
            return None;
        };
        let needed = match (self, status) {
            (Self::Expanded | Self::History | Self::Preview, _)
            | (_, ToolStatus::Error | ToolStatus::Unknown) => true,
            (Self::Inline(_), ToolStatus::Ok) if tool == "bash" => true,
            (
                Self::Inline(true)
                | Self::Single { diffs: true }
                | Self::Branch { diffs: true, .. },
                ToolStatus::Ok,
            ) => {
                matches!(tool.as_str(), "edit" | "write")
            }
            _ => false,
        };
        needed.then(|| Request::for_item(item)).flatten()
    }
}

pub(super) fn image(img: &ImageInfo) -> String {
    let size = if img.bytes < 1024 {
        format!("{} B", img.bytes)
    } else {
        format!("{} KiB", img.bytes.div_ceil(1024))
    };
    format!("[image: {}, {size}]", img.media_type)
}

#[cfg(test)]
pub(super) fn render(kind: &ItemKind, w: u16, detail: Detail, captured: Option<&Preview>) -> Rows {
    let mut rows = Rows::default();
    render_into(&mut rows, kind, w, detail, captured, usize::MAX);
    rows
}

pub(super) fn render_into(
    out: &mut Rows,
    kind: &ItemKind,
    w: u16,
    detail: Detail,
    captured: Option<&Preview>,
    cap: usize,
) {
    let ItemKind::Tool {
        tool,
        status,
        preview,
        summarized,
        evidence,
        operator,
        artifact,
        target,
        images,
        children,
        ..
    } = kind
    else {
        return;
    };
    let cap = cap.saturating_add(out.rows.len());
    let branch = match detail {
        Detail::Branch { last, .. } => Some(last),
        _ => None,
    };
    let mut head = match branch {
        Some(last) => Row::plain(if last { "└ " } else { "├ " }, BORDER),
        None if detail == Detail::Preview => Row::plain("Preview · ", DIM),
        None => Row::plain(
            match status {
                ToolStatus::Error => "× ",
                ToolStatus::Unknown => "? ",
                ToolStatus::Skipped | ToolStatus::Interrupted => "– ",
                ToolStatus::Ok if tool == "subagent" => "✓ ",
                ToolStatus::Ok | ToolStatus::Yielded | ToolStatus::StopRequested => "• ",
            },
            status_style(*status),
        ),
    };
    let web = matches!(tool.as_str(), "web_search" | "web_fetch");
    let preview = if detail == Detail::History {
        summarized.as_deref().unwrap_or(preview)
    } else {
        preview.as_str()
    };
    let summary = if web && detail != Detail::History && *status == ToolStatus::Ok {
        evidence.preview()
    } else {
        None
    };
    let partial = artifact.as_ref().is_some_and(|a| !a.complete);
    let partial_label = branch.is_none()
        && (partial
            || (summary.is_none() && captured.is_none() && preview.contains("[output omitted]")));
    let (labels, style) = if *status == ToolStatus::Ok && evidence.search_incomplete() {
        (&[" · incomplete", "incomplete", "inc", "?"][..], WARN)
    } else {
        (status_labels(*status, partial_label), status_style(*status))
    };
    let separate = title(
        &mut head,
        tool,
        target.as_deref(),
        labels,
        w,
        detail.expanded(),
    );
    if !detail.expanded()
        && labels.is_empty()
        && let Some(summary) = &summary
    {
        // Don't sacrifice the target on narrow screens for a success note.
        let note = format!(" · {summary}");
        if width(&head.text(), w) + width(&note, w) <= usize::from(w) {
            head.push(&note, DIM);
        }
    }
    let text = captured.map_or(preview, |p| &p.text);
    let show_change = matches!(tool.as_str(), "edit" | "write")
        && *status == ToolStatus::Ok
        && !matches!(
            detail,
            Detail::Inline(false)
                | Detail::Single { diffs: false }
                | Detail::Branch { diffs: false, .. }
        );
    let clipped = captured.is_some_and(|p| p.clipped);
    // Past the capture limit the artifact ends in the middle of the
    // command. Only the committed tool preview still has the observed tail.
    let tail = if partial
        && clipped
        && tool == "bash"
        && !preview.is_empty()
        && preview != "[output omitted]"
    {
        let start = preview.ceil_char_boundary(preview.len().saturating_sub(TAIL));
        Some(&preview[start..])
    } else {
        captured.and_then(|p| p.tail.as_deref())
    };
    // A tool preview may itself contain a unified diff. Only the write
    // artifact is guaranteed to be literal file content.
    let diff = show_change && (tool == "edit" || captured.is_none());
    let (changes, extra) = if diff {
        summarize_diff(&mut head, text, partial || clipped, !detail.expanded())
    } else if show_change && !detail.expanded() {
        // A write captures the new file verbatim. Even hunk headers and
        // newline markers are file content, not diff instructions.
        let mut lines = text.lines();
        let preview = lines
            .by_ref()
            .take(8)
            .map(|s| (s, diff::Line::Context))
            .collect();
        (preview, lines.count())
    } else {
        (Vec::new(), 0)
    };
    // The recorded !/!! input already heads an operator command. Only
    // add a result heading when it carries a warning or other new detail.
    if detail == Detail::Preview
        || !*operator
        || tool != "bash"
        || !labels.is_empty()
        || !children.is_empty()
    {
        out.push(suffix(head, w, labels, style, children), 0);
    }
    let error = *status == ToolStatus::Error;
    let rail = output_rail(w, branch, error);
    if let Some(target) = separate {
        // Keep a wrapped command distinct from its output, but start both
        // at the same column even when a narrow terminal shortens the rail.
        let indent = " ".repeat(width(&rail.text(), w));
        target_rows(out, target, w, &Row::plain(indent, DIM));
    }
    if let Some(summary) = summary {
        if detail.expanded() {
            output_line(out, true, summary, DIM, &rail, w, 1);
        }
    } else if detail.expanded() {
        let prose = prose_output(tool, *status);
        let mut parser = diff::Parser::default();
        let header_rows = out.rows.len();
        let mut at = 1;
        if error
            && captured.is_some()
            && let Some(err) = diagnostic(preview)
            && !text.contains(err)
            && !tail.is_some_and(|s| s.contains(err))
        {
            output_line(out, true, err, ERR, &rail, w, at);
            at += err.len() + 1;
        }
        let text = if error
            && out.rows.len() == header_rows
            && text.trim().is_empty()
            && tail.is_none_or(|s| s.trim().is_empty())
        {
            "Tool failed"
        } else {
            text
        };
        for raw in text.split_inclusive('\n') {
            // History anchors use original byte positions, including CRLFs.
            // Strip terminators only for presentation.
            let start = at;
            at += raw.len();
            let line = raw
                .strip_suffix("\r\n")
                .or_else(|| raw.strip_suffix('\n'))
                .unwrap_or(raw);
            let style = if error {
                ERR
            } else if diff {
                parser.parse(line).style()
            } else {
                Style::default()
            };
            output_line(out, prose, line, style, &rail, w, start);
        }
        if let Some(tail) = tail {
            out.literal("…", DIM, &rail, &rail, w, at);
            at += 1;
            let style = if error { ERR } else { Style::default() };
            out.literal(tail, style, &rail, &rail, w, at);
            at += tail.len() + 1;
        }
        for img in images {
            metadata(out, &image(img), w, at);
            at += 1;
        }
        if let Some(a) = artifact {
            if captured.is_some_and(|p| p.clipped) {
                metadata(out, "[Preview limited to 64 KiB]", w, at);
            } else if captured.is_none() {
                let id: String = a.id.0.chars().take(12).collect();
                let label = if a.complete {
                    "full output captured"
                } else {
                    "partial output captured"
                };
                metadata(out, &format!("[{label}: artifact {id}]"), w, at);
            }
        }
    } else if matches!(status, ToolStatus::Error | ToolStatus::Unknown) {
        let fallback = if error {
            "Tool failed"
        } else {
            "No outcome recorded"
        };
        let text = diagnostic(preview)
            .or_else(|| diagnostic(text))
            .unwrap_or(fallback);
        let summary;
        let text = if error
            && tool == "bash"
            && let Some(ion_session::CommandReceipt {
                exit_code: Some(exit),
                diagnostic: cause,
                ..
            }) = evidence.receipt()
            && !cause.is_empty()
        {
            summary = format!("exit {exit} · {}", cause.lines().next().unwrap_or_default());
            &summary
        } else {
            text
        };
        // Keep compact diagnostics bounded even for a single enormous
        // stderr line, but show a wrap rather than silently losing the cause.
        let limit = cap.saturating_sub(out.rows.len()).min(3);
        if limit > 0 {
            let style = status_style(*status);
            let clipped = out.wrap_selected(
                &[crate::Span::new(text, style)],
                |_, off| 1 + off,
                (&rail, &rail),
                w,
                BreakPolicy::Prose,
                Window::Head(limit),
            );
            if clipped && let Some(last) = out.rows.last_mut() {
                last.push("…", style);
                *last = last.clipped(w);
            }
        }
    } else if (diff && tool == "edit") || !changes.is_empty() {
        // A one-line preview should show an actual change, not just its coordinates.
        let preview = match changes.as_slice() {
            [(_, diff::Line::Hunk), rest @ ..] if !rest.is_empty() && cap == out.rows.len() + 1 => {
                rest
            }
            all => all,
        };
        let mut line_clipped = false;
        for &(line, kind) in preview {
            line_clipped |= line_row(out, line, kind.style(), &rail, w);
        }
        if extra > 0 {
            let more = if partial || clipped { "≥" } else { "" };
            line_row(
                out,
                &format!("… {more}+{extra} more lines (Ctrl+O)"),
                DIM,
                &rail,
                w,
            );
        } else if partial || clipped {
            line_row(out, "… more lines clipped (Ctrl+O)", DIM, &rail, w);
        } else if line_clipped {
            line_row(out, "… lines clipped (Ctrl+O)", DIM, &rail, w);
        } else {
            // Reserve the optional disclosure's identity across widths.
            out.begin_block();
        }
    } else if matches!(detail, Detail::Inline(_))
        && tool == "bash"
        && !status.is_error()
        && (captured.is_some() || preview != "[output omitted]")
    {
        let tail_text = tail.unwrap_or(text);
        let lines = tail_text.lines().filter(|s| !s.trim().is_empty());
        // A single long line can span both slices. Only count terminated
        // lines in the head when the middle of the capture is missing.
        let total = tail_text.lines().count()
            + if tail.is_some() {
                text.matches('\n').count()
            } else {
                0
            };
        let shortened = output_tail(out, lines, Style::default(), &rail, w);
        if total > 3 && !partial {
            let bound = if clipped { "≥" } else { "" };
            line_row(
                out,
                &format!("… Ctrl+O: {bound}{total} lines total"),
                DIM,
                &rail,
                w,
            );
        } else if shortened || clipped || total > 3 {
            line_row(out, "… Ctrl+O for details", DIM, &rail, w);
        } else {
            out.begin_block();
        }
    }
    let room = cap.saturating_sub(out.rows.len());
    if room > 0 && !children.is_empty() {
        nested(out, children, w, detail, branch, room);
    }
}

const NESTED_VISIBLE: usize = 4;

fn compact_children(calls: &[ChildTool], limit: usize) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    if calls.len() <= limit {
        return (0..calls.len()).collect();
    }
    let mut picked = Vec::with_capacity(limit);
    for (i, call) in calls.iter().enumerate() {
        if call.status.is_error() {
            picked.push(i);
            if picked.len() == limit {
                break;
            }
        }
    }
    for i in 0..calls.len() {
        if picked.len() == limit {
            break;
        }
        if !picked.contains(&i) {
            picked.push(i);
        }
    }
    picked.sort_unstable();
    picked
}

fn nested(
    out: &mut Rows,
    children: &[ChildTool],
    w: u16,
    detail: Detail,
    branch: Option<bool>,
    room: usize,
) {
    let base = if branch == Some(false) { "│ " } else { "  " };
    let expanded = detail.expanded();
    let total = children.len();
    let shown = if expanded {
        (0..children.len()).collect::<Vec<_>>()
    } else {
        // Leave the final branch for the omitted count when the dock is short.
        let available = room - usize::from(total > room);
        compact_children(children, NESTED_VISIBLE.min(available))
    };
    let more = total.saturating_sub(shown.len());
    for (pos, &i) in shown.iter().enumerate() {
        let call = &children[i];
        let last = pos + 1 == shown.len() && more == 0;
        let marker = if !call.status.is_error() {
            BORDER
        } else {
            status_style(call.status)
        };
        let mut row = Row::plain(format!("{base}{} ", if last { "└" } else { "├" }), marker);
        let labels = status_labels(call.status, false);
        let separate = title(
            &mut row,
            &call.tool,
            call.target.as_deref(),
            labels,
            w,
            expanded,
        );
        out.push(suffix(row, w, labels, status_style(call.status), &[]), 0);
        if expanded {
            let rail = Row::plain(format!("{base}{} ", if last { " " } else { "│" }), BORDER);
            if let Some(target) = separate {
                target_rows(out, target, w, &rail);
            }
            if call.preview.trim().is_empty() {
                continue;
            }
            let style = if call.status == ToolStatus::Error {
                ERR
            } else {
                Style::default()
            };
            // Nested previews already prefer committed summary evidence.
            let prose = prose_output(&call.tool, call.status);
            for line in call.preview.lines() {
                output_line(out, prose, line, style, &rail, w, 0);
            }
        }
    }
    if more > 0 {
        let call = if more == 1 { "call" } else { "calls" };
        let keys = if expanded { "" } else { " (Ctrl+O)" };
        let row = Row::plain(format!("{base}└ … +{more} more nested {call}{keys}"), DIM);
        out.push(row.clipped(w), 0);
    }
}

// Attachment labels have one synthetic source position, even when wrapped.
fn metadata(out: &mut Rows, text: &str, w: u16, at: usize) {
    let empty = Row::default();
    out.wrap(
        &[crate::Span::new(text, DIM)],
        |_, _| at,
        (&empty, &empty),
        w,
        true,
    );
}

fn prose_output(tool: &str, status: ToolStatus) -> bool {
    status == ToolStatus::Error || matches!(tool, "subagent" | "web_search" | "web_fetch")
}

fn output_line(
    out: &mut Rows,
    prose: bool,
    line: &str,
    style: Style,
    rail: &Row,
    w: u16,
    at: usize,
) {
    out.wrap(
        &[crate::Span::new(line, style)],
        |_, off| at + off,
        (rail, rail),
        w,
        prose,
    );
}

// Bound the tail by visual rows, not source lines. Scan even a long
// unbroken line without building a Row for every screenful of output.
pub(super) fn output_tail<'a>(
    out: &mut Rows,
    lines: impl DoubleEndedIterator<Item = &'a str>,
    style: Style,
    rail: &Row,
    w: u16,
) -> bool {
    const LIMIT: usize = 3;
    let mut tail = lines.rev().take(LIMIT).collect::<Vec<_>>();
    if tail.is_empty() {
        return false;
    }
    tail.reverse();
    let at = out.rows.len();
    out.wrap_selected(
        &[crate::Span::new(tail.join("\n"), style)],
        |_, off| at + off,
        (rail, rail),
        w,
        BreakPolicy::Literal,
        Window::Tail(LIMIT),
    )
}

fn diagnostic(text: &str) -> Option<&str> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[output omitted]");
    let first = lines.next()?;
    if first.ends_with("Traceback (most recent call last):") {
        return lines.next_back().or(Some(first));
    }
    Some(first)
}

// Compact rows can elide a target. History must still show and search it, including
// when a status suffix takes the last columns. All header rows share source 0.
fn title<'a>(
    head: &mut Row,
    tool: &str,
    target: Option<&'a str>,
    labels: &[&str],
    w: u16,
    expanded: bool,
) -> Option<&'a str> {
    if expanded && let Some(target) = target {
        let mut text = head.text();
        text.push_str(label(tool));
        text.push(' ');
        text.push_str(target);
        if let Some(status) = labels.first() {
            text.push_str(status);
        }
        if width(&text, w) > usize::from(w) {
            name(head, tool, None);
            return Some(target);
        }
    }
    name(head, tool, target);
    None
}

fn target_rows(out: &mut Rows, target: &str, w: u16, rail: &Row) {
    out.wrap(
        &[crate::Span::new(target, Style::default())],
        |_, _| 0,
        (rail, rail),
        w,
        false,
    );
}

// Stored target previews already elide the middle. Shrink around that
// omission instead of clipping the last operand a second time.
pub(super) fn compact_title(head: &Row, w: u16) -> Row {
    if let Some((target, prefix)) = head.spans.split_last() {
        let used: usize = prefix.iter().map(|s| width(&s.text, w)).sum();
        let room = usize::from(w).saturating_sub(used) as u16;
        if room < 5 || width(&target.text, w) <= usize::from(room) {
            return head.clipped(w);
        }
        if let Some((start, end)) = target.text.split_once('…')
            && !end.is_empty()
        {
            let left = clip(start, room / 2 + 1);
            let left = left.trim_end_matches('…');
            let right = clip_left(&target.text[start.len()..], room - width(left, room) as u16);
            let mut row = head.clone();
            row.spans[prefix.len()].text = format!("{left}{right}");
            return row.clipped(w);
        }
        // Keep the final operand or distinguishing job ID suffix on one line.
        if room >= 18 {
            let mut row = head.clone();
            row.spans[prefix.len()].text = clip_middle(&target.text, room);
            return row.clipped(w);
        }
    }
    head.clipped(w)
}

fn fit_label<'a>(w: u16, labels: &[&'a str]) -> (u16, &'a str) {
    for &label in labels {
        let Some(left) = usize::from(w).checked_sub(width(label, w)) else {
            continue;
        };
        if !label.starts_with(' ') {
            return (0, label);
        }
        if left >= 2 {
            return (left as u16, label);
        }
    }
    (w, "")
}

fn suffix(head: Row, w: u16, labels: &[&str], style: Style, children: &[ChildTool]) -> Row {
    // Reserve the parent's own outcome first. A successful parent can
    // still have failed children, even when only the header is visible.
    let (room, outcome) = fit_label(w, labels);
    let mut row = if children.is_empty() || room == 0 {
        compact_title(&head, room)
    } else {
        child_summary(head, room, children)
    };
    row.push(outcome, style);
    row
}

fn child_summary(mut head: Row, room: u16, children: &[ChildTool]) -> Row {
    let n = children.len();
    let calls = format!(" · {n} call{}", if n == 1 { "" } else { "s" });
    let failed = children
        .iter()
        .filter(|c| c.status == ToolStatus::Error)
        .count();
    let failure = if failed == 0 {
        String::new()
    } else {
        format!(" · {failed} failed")
    };
    if width(&head.text(), room) + width(&calls, room) + width(&failure, room) <= usize::from(room)
    {
        head.push(&calls, DIM);
        head.push(&failure, Style { bold: true, ..ERR });
        return head;
    }
    if failed == 0 {
        return compact_title(&head, room);
    }
    let short = format!(" {failed}!");
    let (left, label) = fit_label(room, &[&failure, &short, "!"]);
    let mut row = compact_title(&head, left);
    row.push(label, Style { bold: true, ..ERR });
    row
}

fn status_labels(status: ToolStatus, partial: bool) -> &'static [&'static str] {
    match status {
        ToolStatus::Error => &[" · error", " · err", "error", "err", "E"],
        ToolStatus::Interrupted => &[" · interrupted", " · stop", "stop", "I"],
        ToolStatus::Skipped => &[" · skipped", " · skip", "skipped", "skip", "S"],
        ToolStatus::Unknown => &[" · outcome unknown", " · unknown", "unknown", "unk", "U"],
        ToolStatus::Yielded => &[" · yielded", "yielded", "Y"],
        ToolStatus::StopRequested => &[" · stop requested", " · stopping", "stopping", "S"],
        ToolStatus::Ok if partial => &[" · partial output", " · partial", "partial", "P"],
        ToolStatus::Ok => &[],
    }
}

fn status_style(status: ToolStatus) -> Style {
    match status {
        ToolStatus::Ok
        | ToolStatus::Yielded
        | ToolStatus::StopRequested
        | ToolStatus::Skipped
        | ToolStatus::Interrupted => DIM,
        ToolStatus::Error => ERR,
        ToolStatus::Unknown => WARN,
    }
}

fn label(tool: &str) -> &str {
    match tool {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "bash" => "Bash",
        "web_search" => "Web search",
        "web_fetch" => "Fetch",
        "grep" => "Grep",
        "find" => "Find",
        "ls" => "List",
        "subagent" => "Subagent",
        "compact" => "Compact",
        "codemode" | "code_exec" => "Code Mode",
        _ => tool,
    }
}

fn batch_title<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> String {
    use std::fmt::Write;

    // Declared calls and completed results can arrive in different orders.
    // Count operations, not inferred effects (a Bash call can be a poll).
    let total = names.len();
    let mut counts = [
        ("read", "read", 0),
        ("grep", "search", 0),
        ("ls", "listing", 0),
        ("edit", "edit", 0),
        ("write", "write", 0),
        ("bash", "command", 0),
        ("codemode", "Code Mode call", 0),
        ("subagent", "subagent", 0),
        ("web_search", "web search", 0),
        ("web_fetch", "fetch", 0),
    ];
    let mut names = names.enumerate();
    while let Some((i, name)) = names.next() {
        let key = match name {
            "find" => "grep",
            "code_exec" => "codemode",
            _ => name,
        };
        let Some((_, _, count)) = counts.iter_mut().find(|(k, ..)| *k == key) else {
            if i == 0 && names.all(|(_, other)| other == name) {
                return format!("{total} {} calls", label(name));
            }
            return format!("{total} tool calls");
        };
        *count += 1;
    }
    let mut title = String::new();
    for (_, noun, n) in counts {
        if n == 0 {
            continue;
        }
        if !title.is_empty() {
            title.push_str(" · ");
        }
        let plural = match (n, noun) {
            (1, _) => "",
            (_, "search" | "web search" | "fetch") => "es",
            _ => "s",
        };
        let _ = write!(title, "{n} {noun}{plural}");
    }
    title
}

pub(super) fn name(row: &mut Row, tool: &str, target: Option<&str>) {
    if let Some(target) = target.filter(|s| !s.is_empty()) {
        row.push(label(tool), DIM);
        row.push(" ", DIM);
        row.push(target, Style::default());
    } else {
        row.push(label(tool), Style::default());
    }
}

// Count the entire diff without allocating a row per line. Expanded views
// already render the original text, so only collapsed views need the preview.
fn summarize_diff<'a>(
    head: &mut Row,
    text: &'a str,
    clipped: bool,
    preview: bool,
) -> (Vec<(&'a str, diff::Line)>, usize) {
    let mut rows = Vec::new();
    // The tool heading identifies a single target. Multiple files need their
    // own headers; use hunk counts to exclude header-shaped removals.
    let multi = preview && diff::multiple_files(text);
    let limit = if multi { 12 } else { 8 };
    let mut parser = diff::Parser::default();
    let (mut n, mut add, mut del) = (0, 0, 0);
    for line in text.lines() {
        let kind = parser.parse(line);
        match kind {
            diff::Line::Addition => add += 1,
            diff::Line::Removal => del += 1,
            diff::Line::FileHeader if multi => {}
            diff::Line::Hunk | diff::Line::NoNewline => {}
            _ => continue,
        }
        if preview && n < limit {
            rows.push((line, kind));
        }
        n += 1;
    }
    if n > 0 {
        head.push(" (", DIM);
        head.push(&format!("+{add}"), OK);
        head.push(" ", DIM);
        head.push(&format!("-{del}"), ERR);
        head.push(if clipped { "…)" } else { ")" }, DIM);
    }
    let extra = n - rows.len();
    (rows, extra)
}

/// Inline publication waits for its previews together. Multiple wrappers can
/// publish more child edits than fit in the cache. Split between declarations,
/// not inside a run of siblings that must be sorted together.
pub(crate) fn publication_prefix(batch: &[Item]) -> &[Item] {
    let cap = super::artifact::CAPACITY;
    let Some(next) = batch.get(cap) else {
        return batch;
    };
    let prefix = &batch[..cap];
    if let Some(occ) = occurrence(next)
        && let Some(i) = prefix
            .iter()
            .rposition(|item| occurrence(item).is_none_or(|other| other.seq != occ.seq))
    {
        return &prefix[..=i];
    }
    prefix
}

fn occurrence(item: &Item) -> Option<ion_session::OccurrenceId> {
    match item.kind {
        ItemKind::Tool {
            occ,
            operator: false,
            ..
        } => occ,
        _ => None,
    }
}

/// Only adjacent results of the same declaration can trade display slots.
/// Keep one run of indices, never a reordered copy of the journal or its evidence.
#[derive(Default)]
pub(super) struct BranchOrder {
    start: usize,
    sources: Vec<usize>,
}

impl BranchOrder {
    pub(super) fn source(&mut self, items: &[Item], slot: usize) -> usize {
        let Some(occ) = occurrence(&items[slot]) else {
            return slot;
        };
        let sibling = |item: &Item| occurrence(item).is_some_and(|other| other.seq == occ.seq);
        let end = self.start + self.sources.len();
        // A newly appended sibling invalidates even the first display slot.
        if !(self.start..end).contains(&slot)
            || end > items.len()
            || items.get(end).is_some_and(sibling)
        {
            self.start = items[..slot]
                .iter()
                .rposition(|item| !sibling(item))
                .map_or(0, |i| i + 1);
            self.sources.clear();
            self.sources
                .extend((self.start..items.len()).take_while(|&i| sibling(&items[i])));
            self.sources.sort_by_key(|&i| occurrence(&items[i]));
        }
        self.sources[slot - self.start]
    }

    pub(super) fn slot(&mut self, items: &[Item], source: usize) -> Option<usize> {
        if self.source(items, source) == source {
            return Some(source);
        }
        self.sources
            .iter()
            .position(|&i| i == source)
            .map(|i| self.start + i)
    }
}

/// A recorded assistant response fixes the heading before any result arrives.
/// Only observed results contribute outcomes; undeclared progress stands alone.
#[derive(Debug)]
pub(crate) struct OpenBatch {
    pub start: usize,
    pub seq: ion_session::Seq,
    pub count: usize,
    title: String,
}

impl OpenBatch {
    pub fn declared(item: &Item, start: usize) -> Option<Self> {
        let ItemKind::Assistant(msg) = &item.kind else {
            return None;
        };
        let names: Vec<_> = msg
            .parts
            .iter()
            .filter_map(|part| match part {
                ion_ai::ContentPart::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        (names.len() > 1).then(|| Self {
            start,
            seq: item.id.seq,
            count: names.len(),
            title: batch_title(names.into_iter()),
        })
    }

    pub(super) fn index(&self, item: &Item) -> Option<u16> {
        occurrence(item)
            .filter(|occ| occ.seq == self.seq)
            .map(|occ| occ.idx)
    }
}

#[derive(Default)]
pub(crate) struct GroupRows {
    pub rows: Vec<Row>,
    // The header and optional leading blank precede the indexed rows.
    pub(super) indices: Vec<u16>,
}

impl GroupRows {
    pub(super) fn child(&mut self, idx: u16, rows: impl IntoIterator<Item = Row>) {
        let start = self.rows.len();
        self.rows.extend(rows);
        self.indices
            .extend(std::iter::repeat_n(idx, self.rows.len() - start));
    }
}

pub(crate) fn render_group(
    items: &[Item],
    w: u16,
    lead_blank: bool,
    diffs: bool,
    artifacts: &Artifacts,
    cap: usize,
    open: Option<&OpenBatch>,
) -> GroupRows {
    let mut out = GroupRows::default();
    if cap == 0 || items.is_empty() {
        return out;
    }
    if items.len() == 1 && open.is_none() {
        let lead = lead_blank && cap > 1;
        let room = cap - usize::from(lead);
        let mut child = group_child(&items[0], w, Detail::Single { diffs }, artifacts, room);
        child.rows.truncate(room);
        if lead && !child.rows.is_empty() {
            out.rows.push(Row::default());
        }
        out.rows.extend(child.rows);
        return out;
    }
    // In an unfinished batch, newer successes must not push the first
    // actionable failure out of the preview. Reserve its label and diagnostic
    // before spacing; the final transcript still includes every result.
    let failure = open.and_then(|_| {
        items.iter().position(|item| {
            matches!(
                item.kind,
                ItemKind::Tool {
                    status: ToolStatus::Error | ToolStatus::Unknown,
                    ..
                }
            )
        })
    });
    // In a live batch a separator is optional: spend the last row on a
    // completed branch before adding space above the heading.
    let lead = lead_blank && open.is_none() && cap > 1;
    let mut room = cap - 1 - usize::from(lead);
    let mut children = Vec::new();
    for (i, item) in items.iter().enumerate().rev() {
        if room == 0 {
            break;
        }
        let reserved = failure.is_some_and(|at| i > at);
        let budget = if reserved {
            room.saturating_sub(2)
        } else {
            room
        };
        if budget == 0 {
            continue;
        }
        let newest = i + 1 == items.len();
        let idx = open.and_then(|batch| batch.index(item));
        let last = open.map_or(newest, |batch| {
            idx.is_some_and(|idx| usize::from(idx) + 1 == batch.count)
        });
        let mut child = group_child(item, w, Detail::Branch { last, diffs }, artifacts, budget);
        // Only the newest or pinned branch may lose its detail.
        if !newest && failure != Some(i) && child.rows.len() > budget {
            if reserved {
                continue;
            }
            break;
        }
        child.rows.truncate(budget);
        room -= child.rows.len();
        children.push((idx, child.rows));
    }
    if lead || (lead_blank && room > 0) {
        out.rows.push(Row::default());
    }
    out.rows.push(group_head(items, w, open));
    // Select by recency and failure priority, then display in declaration order.
    children.reverse();
    children.sort_by_key(|(idx, _)| *idx);
    for (idx, rows) in children {
        if let Some(idx) = idx {
            out.child(idx, rows);
        } else {
            out.rows.extend(rows);
        }
    }
    out
}

pub(super) fn group_head(items: &[Item], w: u16, open: Option<&OpenBatch>) -> Row {
    let (mut failed, mut unknown, mut skipped, mut interrupted) = (0, 0, 0, 0);
    let (mut yielded, mut stopping, mut incomplete) = (0, 0, 0);
    for item in items {
        let ItemKind::Tool {
            status, evidence, ..
        } = &item.kind
        else {
            unreachable!()
        };
        match status {
            ToolStatus::Ok => incomplete += usize::from(evidence.search_incomplete()),
            ToolStatus::Yielded => yielded += 1,
            ToolStatus::StopRequested => stopping += 1,
            ToolStatus::Error => failed += 1,
            ToolStatus::Unknown => unknown += 1,
            ToolStatus::Skipped => skipped += 1,
            ToolStatus::Interrupted => interrupted += 1,
        }
    }
    let style = if failed > 0 {
        ERR
    } else if unknown > 0 || incomplete > 0 {
        WARN
    } else {
        DIM
    };
    let n = open.map_or(items.len(), |batch| batch.count);
    let title = open.map_or_else(
        || {
            batch_title(items.iter().map(|item| match &item.kind {
                ItemKind::Tool { tool, .. } => tool.as_str(),
                _ => unreachable!(),
            }))
        },
        |batch| batch.title.clone(),
    );
    let count = n.to_string();
    let make = |text: &str| {
        let mut row = Row::plain("• ", style);
        row.push(text, Style::default());
        row
    };
    let fit_head = |room| {
        if width(&title, w) + 2 <= usize::from(room) {
            make(&title)
        } else if 2 + count.len() + " calls".len() <= usize::from(room) {
            make(&format!("{n} calls"))
        } else {
            Row::plain(&count, Style::default()).clipped(room)
        }
    };
    // The header may be the only visible row. Reserve outcomes before the title.
    let outcomes = [
        (unknown, "unknown", "?"),
        (failed, "failed", "!"),
        (incomplete, "incomplete", "~"),
        (interrupted, "interrupted", "I"),
        (skipped, "skipped", "–"),
        (stopping, "stop requested", "S"),
        (yielded, "yielded", "Y"),
    ];
    let Some((_, _, mark)) = outcomes.iter().find(|(n, ..)| *n != 0) else {
        return fit_head(w);
    };
    let mut label = String::new();
    for compact in [false, true] {
        use std::fmt::Write;
        label.clear();
        for (n, word, symbol) in outcomes {
            if n == 0 {
                continue;
            }
            if compact {
                let _ = write!(label, " {n}{symbol}");
            } else {
                let _ = write!(label, " · {n} {word}");
            }
        }
        let len = width(&label, w);
        if count.len() + len <= usize::from(w) {
            let mut head = fit_head(w - len as u16);
            head.push(
                &label,
                Style {
                    bold: failed > 0 || unknown > 0,
                    ..style
                },
            );
            return head;
        }
    }
    Row::plain(*mark, style).clipped(w)
}

pub(super) fn group_child(
    item: &Item,
    w: u16,
    detail: Detail,
    artifacts: &Artifacts,
    cap: usize,
) -> Rows {
    let req = detail.request(item);
    let captured = req.as_ref().and_then(|r| artifacts.get(&r.item));
    let mut rows = Rows::default();
    render_into(&mut rows, &item.kind, w, detail, captured, cap);
    rows
}

pub(super) fn output_rail(w: u16, branch: Option<bool>, error: bool) -> Row {
    match branch {
        Some(last) if w > 16 => Row::plain(if last { "    " } else { "│   " }, BORDER),
        Some(last) if w > 2 => Row::plain(if last { "  " } else { "│ " }, BORDER),
        Some(_) => Row::default(),
        None => rail(
            w,
            if error {
                Style { dim: true, ..ERR }
            } else {
                BORDER
            },
        ),
    }
}

fn rail(w: u16, style: Style) -> Row {
    match w {
        0..=8 => Row::default(),
        9..=16 => Row::plain("│ ", style),
        _ => Row::plain("  │ ", style),
    }
}

fn line_row(out: &mut Rows, line: &str, style: Style, rail: &Row, w: u16) -> bool {
    let at = out.rows.len();
    out.wrap_selected(
        &[crate::Span::new(line, style)],
        |_, _| at,
        (rail, rail),
        w,
        BreakPolicy::Literal,
        Window::Head(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_session::{ItemId, Seq};

    #[test]
    fn write_shows_published_text_literally_only_when_requested() {
        let kind = ItemKind::Tool {
            evidence: Default::default(),
            occ: None,
            call_id: "w".into(),
            tool: "write".into(),
            target: Some("example.patch".into()),
            status: ToolStatus::Ok,
            preview: "Wrote file.".into(),
            summarized: None,
            artifact: None,
            images: vec![],
            children: vec![],
            operator: false,
        };
        let capture = Preview {
            text: "@@ -1 +1 @@\n-before\n+after\n\\ No newline at end of file\n".into(),
            tail: None,
            clipped: false,
        };
        for detail in [
            Detail::Inline(true),
            Detail::Single { diffs: true },
            Detail::Expanded,
            Detail::History,
        ] {
            let rows = render(&kind, 80, detail, Some(&capture)).rows;
            assert!(rows.iter().any(|r| r.text().contains("+after")));
            assert!(rows.iter().any(|r| r.text().contains("No newline")));
        }
        assert_eq!(
            render(&kind, 80, Detail::Inline(false), Some(&capture))
                .rows
                .len(),
            1
        );
    }

    #[test]
    fn compact_diff_preview_discloses_horizontally_clipped_lines() {
        let prefix = "a".repeat(60);
        let diff = format!("@@ -1,1 +1,1 @@\n-{prefix}_old\n+{prefix}_new\n");
        let item = Item {
            id: ItemId {
                seq: Seq(1),
                sub: 0,
            },
            kind: ItemKind::Tool {
                evidence: Default::default(),
                occ: None,
                call_id: "c1".into(),
                tool: "edit".into(),
                target: Some("src/lib.rs".into()),
                status: ToolStatus::Ok,
                preview: diff,
                summarized: None,
                artifact: None,
                images: Vec::new(),
                children: Vec::new(),
                operator: false,
            },
        };
        assert_eq!(
            super::super::project::Projector::compact(&item, 48).len(),
            1
        );
        let rows = render(&item.kind, 48, Detail::Inline(true), None).rows;
        assert!(
            rows.iter()
                .any(|r| r.text().contains("lines clipped (Ctrl+O)")),
            "{rows:?}"
        );
    }
}
