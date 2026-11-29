//! Presentation of a recorded edit or write observation; patch syntax never determines effect state.
use crate::{
    display_text::{Component, Field, MappedLine, Wrapping, fit_mapped, source_lines, wrap_mapped},
    presentation_style::Role,
};
use ion_core::{ActivityState, ToolActivityKind, TranscriptActivity};
use ratatui::text::{Line, Span};
use serde_json::{Map, Value};
use unicode_width::UnicodeWidthStr;

pub(crate) struct RecordedDiff<'a> {
    pub fields: &'a Map<String, Value>,
    pub text: &'a str,
    pub truncated: bool,
    pub changes: Option<LineChanges>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LineChanges {
    pub added: u64,
    pub removed: u64,
}

impl RecordedDiff<'_> {
    pub(crate) fn hunk_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        source_lines(self.text).filter_map(|(byte, line)| {
            // Patch body lines have a context/addition/removal prefix. A
            // truncated capture can also end in the middle of a header.
            (line.starts_with("@@ -") && line.contains(" @@")).then_some(byte)
        })
    }

    pub(crate) fn heading(&self) -> String {
        let mut heading = "Recorded edit diff".to_owned();
        if let Some(changes) = self.changes {
            heading.push_str(&format!(" · +{} / -{}", changes.added, changes.removed));
        }
        if self.truncated {
            heading.push_str(" · capture truncated");
        }
        heading
    }
}

fn mutation_result(activity: &TranscriptActivity) -> Option<&Map<String, Value>> {
    if !matches!(
        activity.activity.kind,
        ToolActivityKind::Edit | ToolActivityKind::Write
    ) || activity.state != ActivityState::Completed
    {
        return None;
    }
    let result = activity.result.as_ref().filter(|result| !result.is_error)?;
    result.value.as_object()
}

pub(crate) fn recorded(activity: &TranscriptActivity) -> Option<RecordedDiff<'_>> {
    let fields = mutation_result(activity)?;
    let diff = fields.get("diff")?;
    Some(RecordedDiff {
        fields,
        text: diff.get("text")?.as_str()?,
        truncated: diff.get("truncated")?.as_bool()?,
        changes: diff
            .get("added")
            .and_then(Value::as_u64)
            .zip(diff.get("removed").and_then(Value::as_u64))
            .map(|(added, removed)| LineChanges { added, removed }),
    })
}

pub(crate) fn render(
    rows: &mut Vec<MappedLine>,
    activity: &TranscriptActivity,
    prefix: &str,
    width: usize,
    detail: &crate::tool_output::RenderOptions<'_>,
) {
    let Some(diff) = recorded(activity) else {
        if let Some(reason) = mutation_result(activity)
            .and_then(|fields| fields.get("diff_omitted"))
            .and_then(Value::as_str)
        {
            let style = detail.theme.style(Role::Secondary);
            let mut notice = MappedLine::generated(Line::styled("… diff not captured: ", style), 0);
            notice.append(&MappedLine::component(
                Line::styled(reason.to_owned(), style),
                Component::Field(Field::Omission),
                0,
            ));
            let visible = if detail.detail == crate::tool_output::OutputDetail::Expanded {
                notice
            } else {
                fit_mapped(notice, width.saturating_sub(prefix.width() + 2).max(1)).0
            };
            rows.extend(wrap_mapped(
                &format!("{prefix}└ "),
                &format!("{prefix}  "),
                visible,
                width,
                Wrapping::Literal,
            ));
        }
        return;
    };
    const PREVIEW_LINES: usize = 8;
    let expanded = detail.detail == crate::tool_output::OutputDetail::Expanded;
    let mut source = source_lines(diff.text).skip(if expanded { 0 } else { 2 });
    let lines = source
        .by_ref()
        .take(if expanded { usize::MAX } else { PREVIEW_LINES })
        .collect::<Vec<_>>();
    let more = source.next().is_some();
    let footer = if diff.truncated {
        Some(format!(
            "… diff capture truncated · {}",
            detail.details_hint()
        ))
    } else if more {
        Some(format!("… more diff · {}", detail.details_hint()))
    } else if lines.is_empty() {
        Some("No text changes".into())
    } else {
        None
    };
    for (index, (byte, text)) in lines.iter().enumerate() {
        let last = index + 1 == lines.len() && footer.is_none();
        // These are syntax styles only. The Completed state above comes from Core facts.
        let style = detail.theme.style(line_role(text));
        // Bound physical preview rows; long source lines remain in inspection.
        let source = MappedLine::component(
            Line::from(Span::styled((*text).to_owned(), style)),
            Component::Field(Field::Diff),
            *byte,
        );
        let visible = if expanded {
            source
        } else {
            fit_mapped(source, width.saturating_sub(prefix.width() + 2).max(1)).0
        };
        rows.extend(wrap_mapped(
            &format!("{prefix}{}", if last { "└ " } else { "│ " }),
            &format!("{prefix}{}", if last { "  " } else { "│ " }),
            visible,
            width,
            Wrapping::Literal,
        ));
    }
    if let Some(footer) = footer {
        rows.extend(wrap_mapped(
            &format!("{prefix}└ "),
            &format!("{prefix}  "),
            MappedLine::generated(
                Line::styled(
                    crate::display_text::fit_line(
                        &footer,
                        width.saturating_sub(prefix.width() + 2).max(1),
                    ),
                    detail.theme.style(Role::Secondary),
                ),
                0,
            ),
            width,
            Wrapping::Literal,
        ));
    }
}

pub(crate) fn line_role(text: &str) -> Role {
    match text.as_bytes().first() {
        Some(b'+') => Role::Added,
        Some(b'-') => Role::Removed,
        Some(b'@') => Role::Hunk,
        _ => Role::Secondary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation_style::Theme;
    use ion_core::{
        ActivityGroup, ActivityResult, ToolActivity, ToolResultProjection, TranscriptItem,
        TranscriptProjection,
    };
    use serde_json::json;

    #[test]
    fn write_activity_uses_the_same_recorded_diff_presentation() {
        let mut activity = TranscriptActivity {
            identity: ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
                assistant_entry: 1,
                ordinal: 0,
            }),
            call_id: "write-1".into(),
            name: "write".into(),
            activity: ToolActivity {
                kind: ToolActivityKind::Write,
                subject: Some("file".into()),
            },
            arguments: json!({"path":"file"}),
            state: ActivityState::Completed,
            result: Some(ActivityResult {
                projection: Some(ToolResultProjection::Observed),
                value: json!({"path":"file", "diff":{"text":"--- file\n+++ file\n@@ -1 +1 @@\n-old\n+new\n","truncated":false}}),
                artifacts: Vec::new(),
                image_mime_types: vec![],
                is_error: false,
            }),
            children: vec![],
            child_progress: None,
        };
        let mut rows = Vec::new();
        render(
            &mut rows,
            &activity,
            "  ",
            80,
            &crate::tool_output::RenderOptions::new(
                crate::tool_output::OutputDetail::Compact,
                &crate::keybindings::KeyBindings::default(),
                &crate::presentation_style::Theme::default(),
                crate::transcript_render::ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        );
        assert!(rows.iter().any(|row| row.line.to_string().contains("+new")));
        activity.activity.kind = ToolActivityKind::Read;
        assert!(recorded(&activity).is_none());
        activity.activity.kind = ToolActivityKind::Write;
        let reason = format!("existing content: \u{1b}[2J{}", "界🦀".repeat(40));
        activity.result.as_mut().unwrap().value = json!({"diff_omitted":reason});
        for mode in [
            crate::tool_output::OutputDetail::Compact,
            crate::tool_output::OutputDetail::Expanded,
        ] {
            for width in 1..=40 {
                let mut rows = vec![];
                render(
                    &mut rows,
                    &activity,
                    "  ",
                    width,
                    &crate::tool_output::RenderOptions::new(
                        mode,
                        &crate::keybindings::KeyBindings::default(),
                        &crate::presentation_style::Theme::default(),
                        crate::transcript_render::ThinkingVisibility::Hidden,
                        std::path::Path::new("/workspace"),
                    ),
                );
                assert!(rows.iter().all(
                    |row| row.line.width() <= width && !row.line.to_string().contains('\u{1b}')
                ));
                if mode == crate::tool_output::OutputDetail::Compact {
                    assert_eq!(rows.len(), 1);
                }
            }
        }
        assert_eq!(
            activity.result.as_ref().unwrap().value["diff_omitted"],
            reason
        );
    }

    #[test]
    fn preview_bounds_physical_rows_and_inspection_retains_the_recorded_patch() {
        let text = format!(
            "--- old\n+++ new\n@@ -1 +1 @@\n-{}\n+x\u{1b}[2J\n",
            "\u{200b}".repeat(500)
        );
        let mut activity = TranscriptActivity {
            identity: ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
                assistant_entry: 1,
                ordinal: 0,
            }),
            call_id: "edit-1".into(),
            name: "edit".into(),
            activity: ToolActivity {
                kind: ToolActivityKind::Edit,
                subject: Some("file".into()),
            },
            arguments: json!({"path":"file"}),
            state: ActivityState::Completed,
            result: Some(ActivityResult {
                projection: Some(ToolResultProjection::Observed),
                value: json!({"path":"file", "diff":{"text":text,"truncated":true}}),
                artifacts: Vec::new(),
                image_mime_types: vec![],
                is_error: false,
            }),
            children: vec![],
            child_progress: None,
        };
        for width in 1..=40 {
            let mut rows = vec![];
            render(
                &mut rows,
                &activity,
                "│ ",
                width,
                &crate::tool_output::RenderOptions::new(
                    crate::tool_output::OutputDetail::Compact,
                    &crate::keybindings::KeyBindings::default(),
                    &crate::presentation_style::Theme::default(),
                    crate::transcript_render::ThinkingVisibility::Hidden,
                    std::path::Path::new("/workspace"),
                ),
            );
            assert!(rows.len() <= 9, "width {width}: {} rows", rows.len());
            assert!(
                rows.iter().all(
                    |row| row.line.width() <= width && !row.line.to_string().contains('\u{1b}')
                )
            );
            assert!(rows.iter().any(|row| {
                row.line.spans.iter().any(|span| {
                    span.style.fg
                        == crate::presentation_style::Theme::default()
                            .style(Role::Removed)
                            .fg
                })
            }));
            assert!(rows.iter().any(|row| {
                row.line.spans.iter().any(|span| {
                    span.style.fg
                        == crate::presentation_style::Theme::default()
                            .style(Role::Added)
                            .fg
                })
            }));
        }
        let mut expanded = Vec::new();
        render(
            &mut expanded,
            &activity,
            "  ",
            80,
            &crate::tool_output::RenderOptions::new(
                crate::tool_output::OutputDetail::Expanded,
                &crate::keybindings::KeyBindings::default(),
                &crate::presentation_style::Theme::default(),
                crate::transcript_render::ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        );
        let expanded = expanded
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("--- old") && expanded.contains("+++ new"));
        assert!(expanded.contains("diff capture truncated") && !expanded.contains('\u{1b}'));
        let history = TranscriptProjection {
            items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 1, part: 0 },
                turn: 1,
                open: false,
                activities: vec![activity.clone()],
            })],
        };
        let mut detail = crate::transcript_detail::DetailView::new(Some((
            std::num::NonZeroUsize::new(1).unwrap(),
            activity.identity,
        )));
        let theme = Theme::fixed(true);
        detail.prepare_themed(history.items.iter(), &[], 0, 80, &theme);
        let visible = detail.window_rows(80).collect::<Vec<_>>();
        assert!(
            visible
                .iter()
                .any(|row| row.to_string().starts_with("Recorded edit diff")
                    && row.style == theme.style(Role::Heading))
        );
        for (prefix, role) in [
            ("--- old", Role::Removed),
            ("@@", Role::Hunk),
            ("+x", Role::Added),
        ] {
            let line = visible
                .iter()
                .find(|row| row.to_string().starts_with(prefix))
                .unwrap();
            assert_eq!(line.spans[0].style, theme.style(role), "{prefix}");
        }
        let inspection = detail.rows().join("\n");
        assert!(inspection.contains("Recorded edit diff · capture truncated"));
        assert!(inspection.contains("@@ -1 +1 @@") && inspection.contains("+x�[2J"));
        assert!(
            !inspection.contains("\\n"),
            "patch was displayed as escaped JSON"
        );
        assert_eq!(
            activity.result.as_ref().unwrap().value["diff"]["text"],
            text
        );
        activity.state = ActivityState::Unknown;
        assert!(recorded(&activity).is_none());
    }
}
