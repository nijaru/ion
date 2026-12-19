use ion_session::{Item, ItemKind, ToolStatus};

use super::{Choice, MenuKind, PickerRow, TuiApp};

pub(in crate::app) fn bash_result(item: &Item) -> Option<String> {
    let ItemKind::Tool {
        tool,
        status,
        preview,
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
        // This is a historical receipt, not a live process list.
        ToolStatus::Ok if artifact.is_none() && preview.starts_with("Running: command_id=") => {
            "yielded"
        }
        ToolStatus::Ok if artifact.is_none() && preview.starts_with("Stopping: command_id=") => {
            "stop requested"
        }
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
                ..
            } = &item.kind
            else {
                continue;
            };
            let command = if *operator {
                self.transcript.operator_input(item.id.seq)
            } else {
                target.as_deref()
            };
            let command = command
                .unwrap_or("bash")
                .chars()
                .take(180)
                .collect::<String>();
            let mut label = format!("{result}  {}", command.escape_debug());
            if !preview.is_empty() {
                label.push_str("  ·  ");
                label.extend(preview.chars().take(100).flat_map(char::escape_debug));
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
