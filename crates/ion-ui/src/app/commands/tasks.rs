use super::{Choice, MenuKind, PickerRow, TuiApp, prompts::preview};
use crate::{Task, display::clip};
use futures_util::{FutureExt, stream::FuturesUnordered};
use ion_session::{ItemKind, TurnOutcome};
use std::{collections::HashMap, time::Duration};

impl TuiApp {
    pub(in crate::app) fn task_label(&self) -> String {
        let title = self.session.name.as_deref().or_else(|| {
            self.transcript
                .items()
                .iter()
                .rev()
                .find_map(|item| match &item.kind {
                    ItemKind::User(msg) => msg.parts.iter().find_map(ion_ai::ContentPart::text),
                    ItemKind::Operator(text) => Some(text.as_str()),
                    _ => None,
                })
        });
        let title = preview(String::new(), title.unwrap_or_default(), 0);
        let title = match title.trim() {
            "" => "Untitled",
            s => s,
        };
        let mut label = clip(title, 36);
        if let Some(settings) = &self.session.settings {
            let cwd = crate::app::footer::workspace(&settings.cwd, None);
            label.push_str(&format!(" · {}", clip(&cwd, 20)));
        }
        if self.composer.has_draft() {
            label.push_str(" · draft");
        }
        if self.passive {
            label.push_str(" · paused");
        }
        label
    }

    pub(in crate::app) fn show_tasks<'a, H>(
        &mut self,
        parked: &'a [Task<H>],
    ) -> FuturesUnordered<impl Future<Output = PickerRow<Choice>> + use<'a, H>> {
        let mut rows: Vec<_> = parked
            .iter()
            .rev()
            .map(|task| PickerRow {
                id: Choice::Task(task.id),
                label: self.parked[&task.id].label.clone(),
                available: task.session.terminal_error().is_none(),
            })
            .collect();
        distinguish(&mut rows);
        let updates = FuturesUnordered::new();
        for (row, task) in rows.iter_mut().zip(parked.iter().rev()) {
            if !row.available {
                row.label.push_str(" · unavailable");
                continue;
            }
            if task.waits.run.is_none() && task.waits.compact.is_none() {
                continue;
            }
            let mut update = Box::pin(finished(task, row.clone()));
            if let Some(done) = update.as_mut().now_or_never() {
                *row = done;
            } else {
                row.label.push_str(if task.waits.compact.is_some() {
                    " · compacting"
                } else {
                    " · running"
                });
                updates.push(update);
            }
        }
        rows.push(PickerRow {
            id: Choice::NewTask,
            label: "+ New task".into(),
            available: true,
        });
        self.open_menu(MenuKind::Tasks, rows, None);
        updates
    }

    pub(in crate::app) fn tasks_open(&self) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Tasks)
    }

    pub(in crate::app) fn refresh_task(&mut self, row: PickerRow<Choice>) {
        let Some(menu) = self.menu.as_mut().filter(|m| m.kind == MenuKind::Tasks) else {
            return;
        };
        let Some(old) = menu.all_rows.iter_mut().find(|r| r.id == row.id) else {
            return;
        };
        *old = row;
        // A status filter can lose the selected task. Don't let a pending
        // Enter switch to whichever neighbor happens to take its place.
        let rows = menu.matching_rows();
        if rows != menu.picker.rows() {
            menu.picker.replace(rows);
            self.scheduler.immediate();
        }
    }
}

// A run receipt spans continuations and cleanup. Dropping this wait on Esc
// leaves the original receipt with its owner for reattachment or shutdown.
async fn finished<H>(task: &Task<H>, mut row: PickerRow<Choice>) -> PickerRow<Choice> {
    if let Some(run) = &task.waits.run {
        row.label.push_str(match run.wait().await {
            Err(_) => " · failed",
            Ok(summary) => match summary.outcome {
                TurnOutcome::Failed(_) => " · failed",
                TurnOutcome::Stopped => " · stopped",
                TurnOutcome::MaxTokens => " · token limit",
                TurnOutcome::Completed => " · finished",
            },
        });
    } else if task.waits.compact.is_some() {
        // Manual compaction has a single-consumer result. Leave it for reattach.
        loop {
            match task.session.status_detail().await {
                Ok(status) if status.compacting => {
                    tokio::time::sleep(Duration::from_millis(500)).await
                }
                Ok(_) => break,
                Err(_) => {
                    row.available = false;
                    row.label.push_str(" · unavailable");
                    break;
                }
            }
        }
    }
    row
}

fn distinguish(rows: &mut [PickerRow<Choice>]) {
    let mut counts = HashMap::new();
    for row in rows.iter() {
        *counts.entry(row.label.clone()).or_insert(0) += 1;
    }
    counts.retain(|_, n| *n > 1);
    for row in rows {
        if let Some(n) = counts.get_mut(&row.label) {
            row.label.push_str(&format!(" #{n}"));
            *n -= 1;
        }
    }
}
