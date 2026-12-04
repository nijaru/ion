//! Activity tree layout, labels, and source mapping for tool calls.
use super::{ActivityRow, BlockLayout, ContentRoot, ThinkingVisibility, clean_inline};
use crate::{
    display_text::{Component, Field, MappedLine, Wrapping, fit_line, fit_mapped, wrap_mapped},
    presentation_style::{Role, Theme},
    tool_output::{
        OutputDetail, RecordedExit, RenderOptions, compact_model_notice, model_result_notice,
    },
};
use ion_core::{
    ActivityGroup, ActivityState, ToolActivityKind, ToolResultNotice, TranscriptActivity,
    TranscriptItem,
};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

const MAX_COALESCED_SUBJECTS: usize = 3;

pub(crate) fn kind_label(kind: ToolActivityKind) -> &'static str {
    match kind {
        ToolActivityKind::Read => "read",
        ToolActivityKind::List => "list",
        ToolActivityKind::Search => "search",
        ToolActivityKind::Edit => "edit",
        ToolActivityKind::Write => "write",
        ToolActivityKind::Command => "command",
        ToolActivityKind::Ask => "ask",
        ToolActivityKind::Subagent => "subagent",
        ToolActivityKind::External => "external",
    }
}

pub(crate) fn state_label(state: ActivityState) -> &'static str {
    match state {
        ActivityState::Queued => "queued",
        ActivityState::Running => "running",
        ActivityState::Completed => "completed",
        ActivityState::Failed => "failed",
        ActivityState::Cancelled => "cancelled",
        ActivityState::TimedOut => "timed out",
        ActivityState::Rejected => "rejected",
        ActivityState::Unknown => "unknown",
    }
}

/// Attention is a semantic affordance over the same blocks, not a second
/// operation-shaped transcript. Only a clipped source needs it.
pub(crate) struct Attention {
    pub source: ion_core::TranscriptSource,
    pub activity: usize,
    pub nested: bool,
    pub row: Line<'static>,
}
pub(crate) fn context_summary(
    items: &[TranscriptItem],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let activities = items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::ActivityGroup(group) => Some(group.activities.as_slice()),
            _ => None,
        })
        .flatten();
    if activities.clone().next().is_none() {
        return vec![];
    }
    let mut rows = Vec::new();
    crate::display_text::push_styled(
        &mut rows,
        "",
        "",
        Line::styled(group_header(activities), theme.style(Role::Heading)),
        width,
    );
    rows
}
pub(crate) fn attention(
    items: &[TranscriptItem],
    width: usize,
    detail: &RenderOptions<'_>,
) -> Option<Attention> {
    items.iter().rev().find_map(|item| {
        let TranscriptItem::ActivityGroup(group) = item else {
            return None;
        };
        group
            .activities
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, parent)| {
                let activity = nested_exception(parent)?;
                let subject =
                    activity_subject(activity, detail.cwd).unwrap_or_else(|| activity.name.clone());
                let text = model_result_notice(activity).map_or_else(
                    || format!("! {} · {subject}", action_label(activity)),
                    |notice| format!("! {} · {subject}", notice.message()),
                );
                Some(Attention {
                    source: group.source,
                    activity: index,
                    nested: !std::ptr::eq(activity, parent),
                    row: Line::styled(
                        fit_line(&text, width),
                        activity_style(
                            activity.state,
                            model_result_notice(activity).is_some(),
                            false,
                            detail.theme,
                        ),
                    ),
                })
            })
    })
}

#[derive(Debug)]
struct DisplayActivity {
    kind: ToolActivityKind,
    summary: String,
    changes: Option<crate::edit_diff::LineChanges>,
    detail: Option<String>,
    output_folded: bool,
    source: std::ops::Range<usize>,
    observation: bool,
    state: ActivityState,
    model_notice: Option<ToolResultNotice>,
}

impl DisplayActivity {
    fn priority(&self) -> u8 {
        match self.state {
            ActivityState::Running => 0,
            ActivityState::Failed
            | ActivityState::Cancelled
            | ActivityState::TimedOut
            | ActivityState::Rejected
            | ActivityState::Unknown => 1,
            ActivityState::Queued => 2,
            ActivityState::Completed if !self.observation => 3,
            ActivityState::Completed => 4,
        }
    }
    fn style(&self, theme: &Theme) -> Style {
        activity_style(
            self.state,
            self.model_notice.is_some(),
            self.observation,
            theme,
        )
    }
}

pub(super) fn render_group(
    block: &mut BlockLayout,
    group: &ActivityGroup,
    width: usize,
    detail: &RenderOptions<'_>,
) {
    if group.activities.is_empty() {
        return;
    }
    let theme = detail.theme;
    let thinking = if detail.thinking == ThinkingVisibility::Visible {
        group.thinking.as_slice()
    } else {
        &[]
    };
    let display = display_activities(&group.activities, detail, thinking);
    let mut notes = thinking.iter().peekable();

    if group.activities.len() == 1 {
        while let Some(note) = notes.next_if(|note| note.before == 0) {
            render_group_thinking(block, note, ("", ""), width, detail);
        }
        let item = &display[0];
        block.activities.push(ActivityRow {
            source: item.source.clone(),
            row: block.rows.len(),
            priority: item.priority(),
        });
        let mut rows = Vec::new();
        push_activity(&mut rows, "• ", "  ", item, width, detail);
        if group.activities[0].children.is_empty()
            && group.activities[0].activity.kind != ToolActivityKind::Command
            && let Some(detail) = &item.detail
        {
            push_detail(&mut rows, "  └ ", "    ", detail, width, theme);
        }
        crate::tool_output::render_activity(&mut rows, &group.activities[0], "  ", width, detail);
        crate::edit_diff::render(&mut rows, &group.activities[0], "  ", width, detail);
        block.extend_activities(&group.activities[..1], rows);
        render_children(block, &group.activities[0].children, "  ", width, detail);
        for note in notes {
            render_group_thinking(block, note, ("", ""), width, detail);
        }
        return;
    }

    block.extend(
        ContentRoot::Block,
        vec![MappedLine::generated(
            Line::styled(
                fit_line(&group_header(group.activities.iter()), width),
                theme.style(Role::Heading),
            ),
            0,
        )],
    );
    let total_children = display.len();
    for (index, item) in display.iter().enumerate() {
        while let Some(note) = notes.next_if(|note| note.before == item.source.start) {
            render_group_thinking(block, note, ("├ ", "│ "), width, detail);
        }
        block.activities.push(ActivityRow {
            source: item.source.clone(),
            row: block.rows.len(),
            priority: item.priority(),
        });
        let mut rows = Vec::new();
        let last = index + 1 == total_children && notes.peek().is_none();
        let branch = if last { "└ " } else { "├ " };
        push_activity(
            &mut rows,
            branch,
            if last { "  " } else { "│ " },
            item,
            width,
            detail,
        );
        if group.activities[item.source.start].children.is_empty()
            && group.activities[item.source.start].activity.kind != ToolActivityKind::Command
            && let Some(detail) = &item.detail
        {
            let prefix = if last { "  └ " } else { "│ └ " };
            push_detail(
                &mut rows,
                prefix,
                if last { "    " } else { "│   " },
                detail,
                width,
                theme,
            );
        }
        if item.source.len() == 1 {
            crate::tool_output::render_activity(
                &mut rows,
                &group.activities[item.source.start],
                if last { "  " } else { "│ " },
                width,
                detail,
            );
        } else {
            crate::tool_output::render_folded_summary(
                &mut rows,
                &group.activities[item.source.clone()],
                if last { "  " } else { "│ " },
                width,
                detail,
            );
        }
        crate::edit_diff::render(
            &mut rows,
            &group.activities[item.source.start],
            if last { "  " } else { "│ " },
            width,
            detail,
        );
        block.extend_activities(&group.activities[item.source.clone()], rows);
        block.extend_folded_observations(
            &group.activities[item.source.clone()],
            if last { "  " } else { "│ " },
            width,
            detail,
        );
        render_children(
            block,
            &group.activities[item.source.start].children,
            if last { "  " } else { "│ " },
            width,
            detail,
        );
    }
    while let Some(note) = notes.next() {
        let prefixes = if notes.peek().is_none() {
            ("└ ", "  ")
        } else {
            ("├ ", "│ ")
        };
        render_group_thinking(block, note, prefixes, width, detail);
    }
}

fn render_group_thinking(
    block: &mut BlockLayout,
    note: &ion_core::GroupThinking,
    prefixes: (&str, &str),
    width: usize,
    detail: &RenderOptions<'_>,
) {
    let root = ContentRoot::Thinking(note.source);
    block.extend(
        root,
        wrap_mapped(
            prefixes.0,
            prefixes.1,
            MappedLine::generated(
                Line::styled("Thinking", detail.theme.style(Role::Secondary)),
                0,
            ),
            width,
            Wrapping::Literal,
        ),
    );
    let body = format!("{}  ", prefixes.1);
    block.extend(
        root,
        wrap_mapped(
            &body,
            &body,
            MappedLine::raw(
                Line::from(Span::styled(
                    note.text.clone(),
                    detail.theme.style(Role::Secondary),
                )),
                0..note.text.len(),
            ),
            width,
            Wrapping::Words,
        ),
    );
}

fn render_children(
    block: &mut BlockLayout,
    children: &[TranscriptActivity],
    prefix: &str,
    width: usize,
    detail: &RenderOptions<'_>,
) {
    let theme = detail.theme;
    let display = display_activities(children, detail, &[]);
    for (index, item) in display.iter().enumerate() {
        let mut rows = Vec::new();
        let last = index + 1 == display.len();
        let continuation = format!("{prefix}{}", if last { "  " } else { "│ " });
        push_activity(
            &mut rows,
            &format!("{prefix}{}", if last { "└ " } else { "├ " }),
            &continuation,
            item,
            width,
            detail,
        );
        crate::edit_diff::render(
            &mut rows,
            &children[item.source.start],
            &continuation,
            width,
            detail,
        );
        if item.source.len() == 1 {
            crate::tool_output::render_activity(
                &mut rows,
                &children[item.source.start],
                &continuation,
                width,
                detail,
            );
        } else {
            crate::tool_output::render_folded_summary(
                &mut rows,
                &children[item.source.clone()],
                &continuation,
                width,
                detail,
            );
        }
        if children[item.source.start].activity.kind != ToolActivityKind::Command
            && let Some(detail) = &item.detail
        {
            push_detail(
                &mut rows,
                &format!("{continuation}└ "),
                &format!("{continuation}  "),
                detail,
                width,
                theme,
            );
        }
        block.extend_activities(&children[item.source.clone()], rows);
        block.extend_folded_observations(
            &children[item.source.clone()],
            &continuation,
            width,
            detail,
        );
    }
}

fn group_header<'a>(activities: impl Iterator<Item = &'a TranscriptActivity>) -> String {
    let mut counts = [0usize; 9];
    let mut queued = 0usize;
    let mut running = 0usize;
    let mut count = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut timed_out = 0usize;
    let mut rejected = 0usize;
    let mut unknown = 0usize;
    let mut withheld = 0usize;
    let mut partial = 0usize;

    for activity in activities {
        count += 1;
        match model_result_notice(activity) {
            Some(ToolResultNotice::Withheld(_)) => withheld += 1,
            Some(ToolResultNotice::Partial(_)) => partial += 1,
            None => {}
        }
        // Count known non-dispatches only in the total and skipped buckets.
        if activity.state != ActivityState::Rejected {
            counts[kind_index(activity.activity.kind)] += 1;
        }
        match activity.state {
            ActivityState::Failed => failed += 1,
            ActivityState::Cancelled => cancelled += 1,
            ActivityState::TimedOut => timed_out += 1,
            ActivityState::Rejected => rejected += 1,
            ActivityState::Unknown => unknown += 1,
            ActivityState::Queued => queued += 1,
            ActivityState::Running => running += 1,
            ActivityState::Completed => {}
        }
    }

    let mut parts = vec![format!(
        "{count} action{}",
        if count == 1 { "" } else { "s" }
    )];
    for (count, label) in [
        (failed, "failed"),
        (running, "running"),
        (queued, "queued"),
        (cancelled, "cancelled"),
        (timed_out, "timed out"),
        (rejected, "skipped"),
        (unknown, "unknown"),
        (withheld, "not shared"),
        (partial, "partial"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    const KINDS: [(usize, &str); 9] = [
        (3, "edit"),
        (4, "write"),
        (5, "command"),
        (6, "ask"),
        (7, "subagent"),
        (8, "external"),
        (0, "read"),
        (1, "list"),
        (2, "search"),
    ];
    for (index, label) in KINDS {
        if counts[index] > 0 {
            parts.push(format!("{} {label}", counts[index]));
        }
    }
    format!("• {}", parts.join(" · "))
}

fn display_activities(
    activities: &[TranscriptActivity],
    detail: &RenderOptions<'_>,
    thinking: &[ion_core::GroupThinking],
) -> Vec<DisplayActivity> {
    if detail.detail == OutputDetail::Expanded {
        return activities
            .iter()
            .enumerate()
            .map(|(index, activity)| display_activity(activity, index, detail))
            .collect();
    }
    let mut display = Vec::new();
    let mut boundaries = thinking.iter().map(|note| note.before).peekable();
    let mut index = 0;
    while index < activities.len() {
        while boundaries.next_if(|before| *before <= index).is_some() {}
        let limit = boundaries.peek().copied().unwrap_or(activities.len());
        let current = &activities[index];
        if is_observation(current.activity.kind)
            && current.state == ActivityState::Completed
            && model_result_notice(current).is_none()
        {
            let kind = current.activity.kind;
            let mut end = index + 1;
            while end < limit
                && activities[end].activity.kind == kind
                && activities[end].state == ActivityState::Completed
                && model_result_notice(&activities[end]).is_none()
            {
                end += 1;
            }
            if end - index > 1 {
                display.push(coalesced_observation(
                    &activities[index..end],
                    index..end,
                    detail.cwd,
                ));
                index = end;
                continue;
            }
        }
        display.push(display_activity(current, index, detail));
        index += 1;
    }
    display
}

fn coalesced_observation(
    activities: &[TranscriptActivity],
    source: std::ops::Range<usize>,
    cwd: &std::path::Path,
) -> DisplayActivity {
    let kind = activities[0].activity.kind;
    let subjects = activities
        .iter()
        .filter_map(|activity| activity_subject(activity, cwd))
        .take(MAX_COALESCED_SUBJECTS)
        .collect::<Vec<_>>();
    let mut summary = completed_verb(kind).to_owned();
    if !subjects.is_empty() {
        summary.push(' ');
        summary.push_str(&subjects.join(", "));
    } else {
        summary.push(' ');
        summary.push_str(&format!("{} items", activities.len()));
    }
    if activities.len() > subjects.len() && !subjects.is_empty() {
        summary.push_str(&format!(" · +{} more", activities.len() - subjects.len()));
    }
    DisplayActivity {
        kind,
        summary,
        detail: None,
        output_folded: false,
        source,
        observation: true,
        state: ActivityState::Completed,
        model_notice: None,
        changes: None,
    }
}

fn nested_exception(activity: &TranscriptActivity) -> Option<&TranscriptActivity> {
    let exceptional = |activity: &TranscriptActivity| {
        matches!(
            activity.state,
            ActivityState::Failed
                | ActivityState::Cancelled
                | ActivityState::TimedOut
                | ActivityState::Rejected
                | ActivityState::Unknown
        )
    };
    if model_result_notice(activity).is_some() {
        return Some(activity);
    }
    activity
        .children
        .iter()
        .rfind(|child| exceptional(child))
        .or_else(|| exceptional(activity).then_some(activity))
}

pub(crate) fn activity_subject(
    activity: &TranscriptActivity,
    cwd: &std::path::Path,
) -> Option<String> {
    let subject = activity.activity.subject.as_deref()?;
    // Shorten only file labels, lexically: command/query text and recorded evidence
    // stay literal, and no filesystem lookup changes the meaning of a symlink.
    let subject = if matches!(
        activity.activity.kind,
        ToolActivityKind::Read
            | ToolActivityKind::List
            | ToolActivityKind::Edit
            | ToolActivityKind::Write
    ) && let Ok(relative) = std::path::Path::new(subject).strip_prefix(cwd)
    {
        if relative.as_os_str().is_empty() {
            "."
        } else {
            relative
                .to_str()
                .expect("a component suffix of a UTF-8 subject remains UTF-8")
        }
    } else {
        subject
    };
    Some(clean_inline(subject))
}

fn display_activity(
    activity: &TranscriptActivity,
    index: usize,
    options: &RenderOptions<'_>,
) -> DisplayActivity {
    let cwd = options.cwd;
    let kind = activity.activity.kind;
    if kind == ToolActivityKind::Subagent {
        return DisplayActivity {
            kind,
            summary: crate::tool_output::delegation::summary(activity),
            changes: None,
            detail: None,
            output_folded: false,
            source: index..index + 1,
            observation: false,
            state: activity.state,
            model_notice: model_result_notice(activity),
        };
    }
    let mut summary = action_label(activity);
    if !activity.children.is_empty() {
        let running = activity
            .children
            .iter()
            .filter(|child| child.state == ActivityState::Running)
            .count();
        let exceptions = activity
            .children
            .iter()
            .filter(|child| {
                !matches!(
                    child.state,
                    ActivityState::Queued | ActivityState::Running | ActivityState::Completed
                )
            })
            .count();
        summary.push_str(&format!(
            " · {} child calls · {running} running · {exceptions} exceptions",
            activity.children.len()
        ));
    }
    let model_notice = model_result_notice(activity);
    if let Some(notice) = model_notice {
        summary.push_str(" · ");
        summary.push_str(compact_model_notice(notice));
    }
    if let Some(subject) = activity_subject(activity, cwd)
        && !subject.is_empty()
    {
        summary.push(' ');
        summary.push_str(&subject);
    }
    if activity.state == ActivityState::Queued {
        summary.push_str(&format!(" · {}", kind_label(kind)));
    }
    append_result_summary(&mut summary, activity);
    if options.detail == OutputDetail::Compact
        && let Some(annotation) = crate::tool_output::compact_read_range(activity)
            .or_else(|| crate::tool_output::compact_discovery_count(activity))
    {
        summary.push_str(" · ");
        summary.push_str(&annotation);
    }
    let detail = activity
        .children
        .iter()
        .rfind(|child| {
            !matches!(
                child.state,
                ActivityState::Completed | ActivityState::Queued | ActivityState::Running
            )
        })
        .or_else(|| {
            activity
                .children
                .iter()
                .find(|child| child.state == ActivityState::Running)
        })
        .map(|child| {
            format!(
                "{} {}",
                action_label(child),
                activity_subject(child, cwd)
                    .as_deref()
                    .unwrap_or(&child.name)
            )
        });
    let observation = is_observation(kind) && activity.children.is_empty();
    DisplayActivity {
        kind,
        summary,
        changes: crate::edit_diff::recorded(activity).and_then(|diff| diff.changes),
        detail,
        output_folded: options.detail == OutputDetail::Compact
            && crate::tool_output::has_folded_command_output(activity),
        source: index..index + 1,
        observation,
        state: activity.state,
        model_notice,
    }
}

pub(super) fn action_label(activity: &TranscriptActivity) -> String {
    let kind = activity.activity.kind;
    match activity.state {
        ActivityState::Queued => "Queued".into(),
        ActivityState::Running => running_verb(kind).into(),
        ActivityState::Completed => completed_verb(kind).into(),
        ActivityState::Cancelled => "Cancelled".into(),
        ActivityState::TimedOut => "Timed out".into(),
        ActivityState::Rejected => "Skipped".into(),
        ActivityState::Unknown => "Interrupted".into(),
        ActivityState::Failed => {
            if kind == ToolActivityKind::Command
                && let Some(exit) = activity
                    .result
                    .as_ref()
                    .and_then(|result| RecordedExit::from_value(&result.value))
            {
                return match exit {
                    RecordedExit::Code(code) => format!("Exited {code}"),
                    RecordedExit::Signal(signal) => format!("Terminated by signal {signal}"),
                    RecordedExit::Unavailable => "Exit unknown".into(),
                };
            }
            failed_label(kind).into()
        }
    }
}

fn append_result_summary(summary: &mut String, activity: &TranscriptActivity) {
    if activity.state != ActivityState::Completed {
        return;
    }
    let Some(result) = &activity.result else {
        return;
    };
    match activity.activity.kind {
        ToolActivityKind::Edit => {
            if let Some(count) = result
                .value
                .get("replacements")
                .and_then(serde_json::Value::as_u64)
            {
                summary.push_str(&format!(
                    " · {count} replacement{}",
                    if count == 1 { "" } else { "s" }
                ));
            }
        }
        ToolActivityKind::Write => {
            if result
                .value
                .get("created")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && summary.starts_with("Wrote")
            {
                summary.replace_range(..5, "Created");
            }
            if let Some(bytes) = result
                .value
                .get("bytes")
                .and_then(serde_json::Value::as_u64)
            {
                summary.push_str(&format!(" · {bytes} B"));
            }
        }
        _ => {}
    }
}

fn is_observation(kind: ToolActivityKind) -> bool {
    matches!(
        kind,
        ToolActivityKind::Read | ToolActivityKind::List | ToolActivityKind::Search
    )
}

fn kind_index(kind: ToolActivityKind) -> usize {
    match kind {
        ToolActivityKind::Read => 0,
        ToolActivityKind::List => 1,
        ToolActivityKind::Search => 2,
        ToolActivityKind::Edit => 3,
        ToolActivityKind::Write => 4,
        ToolActivityKind::Command => 5,
        ToolActivityKind::Ask => 6,
        ToolActivityKind::Subagent => 7,
        ToolActivityKind::External => 8,
    }
}

fn running_verb(kind: ToolActivityKind) -> &'static str {
    match kind {
        ToolActivityKind::Read => "Reading",
        ToolActivityKind::List => "Listing",
        ToolActivityKind::Search => "Searching",
        ToolActivityKind::Edit => "Editing",
        ToolActivityKind::Write => "Writing",
        ToolActivityKind::Command => "Running",
        ToolActivityKind::Ask => "Asking",
        ToolActivityKind::Subagent => "Delegating",
        ToolActivityKind::External => "Calling",
    }
}

fn completed_verb(kind: ToolActivityKind) -> &'static str {
    match kind {
        ToolActivityKind::Read => "Read",
        ToolActivityKind::List => "Listed",
        ToolActivityKind::Search => "Searched",
        ToolActivityKind::Edit => "Edited",
        ToolActivityKind::Write => "Wrote",
        ToolActivityKind::Command => "Ran",
        ToolActivityKind::Ask => "Asked",
        ToolActivityKind::Subagent => "Delegated",
        ToolActivityKind::External => "Called",
    }
}

fn failed_label(kind: ToolActivityKind) -> &'static str {
    match kind {
        ToolActivityKind::Read => "Read failed",
        ToolActivityKind::List => "List failed",
        ToolActivityKind::Search => "Search failed",
        ToolActivityKind::Edit => "Edit failed",
        ToolActivityKind::Write => "Write failed",
        ToolActivityKind::Command => "Command failed",
        ToolActivityKind::Ask => "Ask failed",
        ToolActivityKind::Subagent => "Subagent failed",
        ToolActivityKind::External => "Call failed",
    }
}

fn activity_style(state: ActivityState, notice: bool, observation: bool, theme: &Theme) -> Style {
    let role = if notice {
        Role::Warning
    } else {
        match state {
            ActivityState::Failed | ActivityState::Rejected => Role::Error,
            ActivityState::Unknown | ActivityState::Cancelled | ActivityState::TimedOut => {
                Role::Warning
            }
            ActivityState::Running => Role::Running,
            ActivityState::Completed if !observation => Role::Heading,
            ActivityState::Queued | ActivityState::Completed => Role::Secondary,
        }
    };
    theme.style(role)
}
fn push_activity(
    rows: &mut Vec<MappedLine>,
    prefix: &str,
    continuation: &str,
    item: &DisplayActivity,
    width: usize,
    detail: &RenderOptions<'_>,
) {
    let theme = detail.theme;
    let summary_source = |line, start| {
        if item.source.len() == 1 {
            MappedLine::component(line, Component::Field(Field::Summary), start)
        } else {
            // A fold is not the concatenation of its members' summary components.
            MappedLine::generated(line, 0)
        }
    };
    let style = item.style(theme);
    let mut source = summary_source(Line::styled(item.summary.clone(), style), 0);
    if let Some(changes) = item.changes {
        let suffix = Line::from(vec![
            Span::raw(" · "),
            Span::styled(format!("+{}", changes.added), theme.style(Role::Added)),
            Span::raw(" / "),
            Span::styled(format!("-{}", changes.removed), theme.style(Role::Removed)),
        ])
        .style(style);
        let available = width.saturating_sub(Line::from(prefix).width());
        if detail.detail == OutputDetail::Compact && suffix.width() <= available / 2 {
            // Reserve the counts before clipping the label. Keep the suffix's
            // original summary offset for anchors across resize and expansion.
            source = fit_mapped(source, available - suffix.width()).0;
        }
        source.append(&summary_source(suffix, item.summary.len()));
    }
    let continuation = if item.kind == ToolActivityKind::Subagent
        || (detail.detail == OutputDetail::Compact && item.kind == ToolActivityKind::Command)
    {
        // A command header should leave room for the result and the next action.
        // Match wrap_mapped's prefix policy at widths too small for the branch.
        let prefix_width = prefix.width();
        let available = if prefix_width < width {
            width - prefix_width
        } else {
            width
        };
        let suffix = Line::styled(" · output folded", theme.style(Role::Secondary));
        if item.output_folded && suffix.width() <= available / 2 {
            source = fit_mapped(source, available - suffix.width()).0;
            source.append(&MappedLine::generated(suffix, 0));
        } else {
            source = fit_mapped(source, available).0;
        }
        prefix
    } else {
        continuation
    };
    rows.extend(wrap_mapped(
        prefix,
        continuation,
        source,
        width,
        Wrapping::Literal,
    ));
}
fn push_detail(
    rows: &mut Vec<MappedLine>,
    prefix: &str,
    continuation: &str,
    text: &str,
    width: usize,
    theme: &Theme,
) {
    rows.extend(wrap_mapped(
        prefix,
        continuation,
        MappedLine::component(
            Line::from(Span::raw(text.to_owned())).style(theme.style(Role::Secondary)),
            Component::Field(Field::Detail),
            0,
        ),
        width,
        Wrapping::Literal,
    ));
}

impl BlockLayout {
    /// Retained fields keep their member root even when shared chrome coalesces.
    fn extend_folded_observations(
        &mut self,
        activities: &[TranscriptActivity],
        prefix: &str,
        width: usize,
        detail: &RenderOptions<'_>,
    ) {
        if activities.len() <= 1 {
            return;
        }
        for activity in activities {
            let mut rows = Vec::new();
            crate::tool_output::render_folded_observation(
                &mut rows, activity, prefix, width, detail,
            );
            self.extend(ContentRoot::Activity(activity.identity), rows);
        }
    }

    fn extend_activities(&mut self, activities: &[TranscriptActivity], rows: Vec<MappedLine>) {
        let first = activities
            .first()
            .expect("display activity has source occurrences");
        let start = self.rows.len();
        self.extend(ContentRoot::Activity(first.identity), rows);
        if activities.len() == 1 {
            return;
        }
        for origins in &mut self.provenance[start..] {
            let source = origins.clone();
            for activity in &activities[1..] {
                origins.extend(
                    source.iter().map(|(_, origin)| {
                        (ContentRoot::Activity(activity.identity), origin.clone())
                    }),
                );
            }
        }
    }
}
