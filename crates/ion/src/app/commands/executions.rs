use ion_session::{ItemKind, ToolStatus};

use super::{Choice, MenuKind, PickerRow, TuiApp};

impl TuiApp {
    pub(in crate::app) fn review_commands(&mut self) {
        if !self.history_ready() {
            return;
        }
        let mut rows = Vec::new();
        for item in self.transcript.items() {
            match &item.kind {
                ItemKind::Tool {
                    tool,
                    operator,
                    status,
                    target,
                    preview,
                    artifact,
                    ..
                } if tool == "bash" => {
                    let command = if *operator {
                        self.transcript.operator_input(item.id.seq)
                    } else {
                        target.as_deref()
                    };
                    let verdict = match status {
                        // This is a historical receipt, not a live process list.
                        ToolStatus::Ok
                            if artifact.is_none()
                                && preview.starts_with("Running: command_id=") =>
                        {
                            "yielded"
                        }
                        ToolStatus::Ok
                            if artifact.is_none()
                                && preview.starts_with("Stopping: command_id=") =>
                        {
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
                    let command = command
                        .unwrap_or("bash")
                        .chars()
                        .take(180)
                        .collect::<String>();
                    let mut label = format!(
                        "#{} {verdict}{partial}  {}",
                        item.id.seq.0,
                        command.escape_debug()
                    );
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
                _ => {}
            }
        }
        if rows.is_empty() {
            self.status = Some("No shell commands recorded".into());
            return;
        }
        rows.reverse();
        self.open_menu(MenuKind::Commands, rows, None);
    }
}
