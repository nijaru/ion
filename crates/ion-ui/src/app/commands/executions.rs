use ion_session::{Item, ItemKind, ToolStatus};

use super::{Choice, MenuKind, PickerRow, TuiApp};

pub(in crate::app) fn bash_result(item: &Item) -> Option<String> {
    let ItemKind::Tool {
        tool,
        status,
        artifact,
        ..
    } = &item.kind
    else {
        return None;
    };
    if tool != "bash" {
        return None;
    }
    let verdict = match status {
        ToolStatus::Yielded => "yielded",
        ToolStatus::StopRequested => "stop requested",
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "failed",
        ToolStatus::Interrupted => "interrupted",
        ToolStatus::Skipped => "skipped",
        ToolStatus::Unknown => "unknown",
    };
    let partial = if artifact.as_ref().is_some_and(|a| !a.complete) {
        " · partial"
    } else {
        ""
    };

    Some(format!("#{} {verdict}{partial}", item.id.seq.0))
}

// Keep shell quoting literal so a pasted command can match the picker row.
fn append_inline(label: &mut String, text: &str, limit: usize) {
    for ch in text.chars().take(limit) {
        match ch {
            '\'' | '"' | '\\' => label.push(ch),
            _ => label.extend(ch.escape_debug()),
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn review_commands(&mut self) {
        if !self.history_ready() {
            return;
        }
        let mut rows = Vec::new();
        for item in self.transcript.items() {
            let Some(result) = bash_result(item) else {
                continue;
            };
            let ItemKind::Tool {
                operator,
                target,
                preview,
                evidence,
                status,
                ..
            } = &item.kind
            else {
                continue;
            };
            let command = if *operator {
                self.transcript.operator_input(item.id)
            } else {
                target.as_deref()
            };
            let mut label = format!("{result}  ");
            append_inline(&mut label, command.unwrap_or("bash"), 180);
            if !preview.is_empty() {
                let detail = if *status == ToolStatus::Error
                    && let Some(ion_session::CommandReceipt {
                        diagnostic: cause, ..
                    }) = evidence.receipt()
                    && !cause.is_empty()
                {
                    cause
                } else {
                    preview
                };
                label.push_str("  ·  ");
                append_inline(&mut label, detail, 100);
            }
            if let Some(id) = evidence.receipt().and_then(|r| r.id.as_deref()) {
                label.push_str(" · ");
                label.push_str(id);
            }
            rows.push(PickerRow {
                id: Choice::Command(item.id),
                label,
                available: true,
            });
        }
        if rows.is_empty() {
            self.status = Some("No shell commands recorded".into());
            return;
        }
        rows.reverse();
        self.open_menu(MenuKind::Commands, rows, None);
    }
}
