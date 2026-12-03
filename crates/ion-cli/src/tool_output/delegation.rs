//! Literal summaries of child observations and committed receipts.
use ion_core::{ChildRunPhase, ToolActivityKind, TranscriptActivity};
use ratatui::text::Line;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use super::{OutputDetail, RenderOptions};
use crate::{
    display_text::{Component, Field, MappedLine, Wrapping, fit_mapped, inert, wrap_mapped},
    presentation_style::Role,
    transcript_render::activity::state_label,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChildRun {
    pub run: Uuid,
    pub session: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskTarget {
    Run(ChildRun),
    Unidentified,
}

fn target(activity: &TranscriptActivity) -> Option<ChildRun> {
    if let Some(live) = &activity.child_progress {
        return Some(ChildRun {
            run: live.run,
            session: live.session,
        });
    }
    let value = &activity.result.as_ref()?.value;
    let uuid = |key: &str| {
        value[key]
            .as_str()?
            .parse::<Uuid>()
            .ok()
            .filter(|id| !id.is_nil())
    };
    Some(ChildRun {
        run: uuid("id")?,
        session: uuid("child_session")?,
    })
}

/// Select a child only if this detail identifies a single delegation.
pub(crate) fn detail_target(activity: &TranscriptActivity) -> Option<TaskTarget> {
    let mut calls = std::iter::once(activity)
        .chain(&activity.children)
        .filter(|activity| activity.activity.kind == ToolActivityKind::Subagent);
    let call = calls.next()?;
    calls
        .next()
        .is_none()
        .then(|| target(call).map_or(TaskTarget::Unidentified, TaskTarget::Run))
}

pub(crate) fn summary(activity: &TranscriptActivity) -> String {
    let result = activity.result.as_ref().map(|result| &result.value);
    let status = result.map_or(state_label(activity.state), |value| {
        let outcome = &value["outcome"];
        if value["transferred"].as_bool() == Some(true) && outcome.is_null() {
            "backgrounded"
        } else if value["startup_timed_out"].as_bool() == Some(true) {
            "startup timed out"
        } else if outcome["execution_timed_out"].as_bool() == Some(true) {
            "timed out"
        } else if outcome["kind"].as_str() == Some("unknown") {
            "outcome unknown"
        } else {
            match outcome.pointer("/receipt/end").and_then(Value::as_str) {
                Some("cancelled") => "cancelled",
                Some("interrupted") => "interrupted",
                _ => state_label(activity.state),
            }
        }
    });
    let mut label = format!("Subagent · {status}");
    if let Some(elapsed) = activity
        .child_progress
        .as_ref()
        .map(|live| live.elapsed_ms)
        .or_else(|| {
            result.and_then(|value| {
                value["outcome"]["elapsed_ms"]
                    .as_u64()
                    .or_else(|| value["elapsed_ms"].as_u64())
            })
        })
    {
        use std::fmt::Write;
        write!(label, " · {}.{:01}s", elapsed / 1000, elapsed % 1000 / 100).expect("String write");
    }
    if let Some(live) = &activity.child_progress {
        label.push_str(" · ");
        match &live.phase {
            ChildRunPhase::Working => label.push_str("working"),
            ChildRunPhase::Model => label.push_str("model"),
            ChildRunPhase::Thinking => label.push_str("thinking"),
            ChildRunPhase::Responding => label.push_str("responding"),
            ChildRunPhase::Stopping => label.push_str("stopping"),
            ChildRunPhase::Tool(tool) => {
                label.push_str("tool ");
                label.push_str(&literal(tool));
            }
        }
    } else if let Some(action @ ("list" | "wait" | "status" | "cancel" | "steer" | "acknowledge")) =
        activity.arguments["action"].as_str()
    {
        label.push_str(" · ");
        label.push_str(action);
    }
    if activity
        .result
        .as_ref()
        .and_then(|result| result.projection.as_ref())
        .and_then(ion_core::ToolResultProjection::notice)
        .is_some()
    {
        label.push_str(" · result not shared with model");
    }
    label
}

pub(crate) fn preview(activity: &TranscriptActivity) -> Option<String> {
    if let Some(live) = &activity.child_progress {
        let output = live.output.as_ref()?;
        if output.observation_gap {
            return Some("Provisional output unavailable after an update gap".into());
        }
        return excerpt("Provisional", &output.text, output.truncated);
    }
    let value = &activity.result.as_ref()?.value;
    let outcome = &value["outcome"];
    if value["transferred"] == true && outcome.is_null() {
        return Some(
            if value["join_expired"] == true {
                "Join budget expired · transferred to /tasks"
            } else {
                "Run transferred to /tasks"
            }
            .into(),
        );
    }
    if let Some(answer) = outcome["answer"].as_str() {
        return excerpt("Report", answer, false);
    }
    if let Some(error) = outcome["error"]
        .as_str()
        .or_else(|| value["error"].as_str())
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
    {
        return excerpt("Error", error, false);
    }
    if let Some(output) = outcome["partial_output"]["text"].as_str() {
        return excerpt(
            "Partial output",
            output,
            outcome["partial_output"]["truncated"] == true,
        );
    }
    None
}

fn excerpt(label: &str, text: &str, truncated: bool) -> Option<String> {
    const MAX_BYTES: usize = 768;
    let end = text.floor_char_boundary(text.len().min(MAX_BYTES));
    let text_prefix = literal(&text[..end]);
    (!text_prefix.is_empty()).then(|| {
        let suffix = if truncated || end < text.len() {
            "…"
        } else {
            ""
        };
        format!("{label} · {text_prefix}{suffix}")
    })
}

fn literal(text: &str) -> String {
    inert(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn render(
    rows: &mut Vec<MappedLine>,
    activity: &TranscriptActivity,
    prefix: &str,
    width: usize,
    options: &RenderOptions<'_>,
) {
    let Some(preview) = preview(activity) else {
        return;
    };
    let field = if activity.child_progress.is_some() {
        Field::ChildProgress
    } else {
        Field::ChildReport
    };
    let source = MappedLine::component(
        Line::styled(preview, options.theme.style(Role::Secondary)),
        Component::Field(field),
        0,
    );
    let available = if prefix.width() < width {
        width - prefix.width()
    } else {
        width
    };
    let limit = if options.detail == OutputDetail::Compact {
        1
    } else {
        3
    };
    if limit == 1 {
        rows.extend(wrap_mapped(
            prefix,
            prefix,
            fit_mapped(source, available).0,
            width,
            Wrapping::Literal,
        ));
        return;
    }
    let mut preview = wrap_mapped(prefix, prefix, source, width, Wrapping::Literal);
    if preview.len() > limit {
        preview.truncate(limit);
        if let Some(row) = preview.last_mut() {
            row.append(&MappedLine::generated(
                Line::styled("…", options.theme.style(Role::Secondary)),
                0,
            ));
            *row = fit_mapped(std::mem::take(row), width).0;
        }
    }
    rows.extend(preview);
}
