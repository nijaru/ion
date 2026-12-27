use super::{Choice, MenuKind, PickerRow, TuiApp};
use crate::Task;
use futures_util::{FutureExt, future::join_all};
use ion_agent::{Run, Session};
use ion_session::{ItemKind, TurnOutcome};
use std::time::Duration;

impl TuiApp {
    pub(in crate::app) fn task_prompt(&self) -> String {
        let text = self
            .transcript
            .items()
            .iter()
            .rev()
            .find_map(|item| match &item.kind {
                ItemKind::User(msg) => msg.parts.iter().find_map(ion_ai::ContentPart::text),
                ItemKind::Operator(text) => Some(text.as_str()),
                _ => None,
            });
        text.unwrap_or_default()
            .chars()
            .take(72)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    }

    pub(in crate::app) async fn show_tasks<H>(&mut self, session: &Session, parked: &[Task<H>]) {
        // Snapshot all owners concurrently so one busy store cannot hold up
        // navigation indefinitely. The selection is the owner ID, not a row.
        let mut rows = join_all(parked.iter().rev().map(|task| {
            let view = self.parked.get(&task.id);
            row(
                &task.session,
                Choice::Task(task.id),
                task.waits.run.as_ref(),
                view.map_or("", |v| &v.prompt),
                view.is_some_and(|v| v.composer.has_draft()),
            )
        }))
        .await;
        rows.push(PickerRow {
            id: Choice::NewTask,
            label: "+ New task".into(),
            available: true,
        });
        let mut current = row(
            session,
            Choice::CurrentTask,
            None,
            &self.task_prompt(),
            self.composer.has_draft(),
        )
        .await;
        current.label.insert_str(0, "current · ");
        rows.push(current);
        self.open_menu(MenuKind::Tasks, rows, None);
    }
}

async fn row(
    session: &Session,
    id: Choice,
    run: Option<&Run>,
    prompt: &str,
    draft: bool,
) -> PickerRow<Choice> {
    let short = session.id().short();
    let location = session
        .history_path()
        .map_or_else(|| "memory".into(), |p| p.display().to_string());
    let result = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::try_join!(session.status_detail(), session.settings())
    })
    .await;
    let label = match result {
        Ok(Ok((status, settings))) => {
            let state = if status.passive() {
                "paused"
            } else if status.compacting {
                "compacting"
            } else if status.running_turn().is_some() {
                "running"
            } else if let Some(run) = run {
                match run.wait().now_or_never() {
                    None => "settling",
                    Some(Err(_)) => "failed",
                    Some(Ok(summary)) => match summary.outcome {
                        TurnOutcome::Failed(_) => "failed",
                        TurnOutcome::Stopped => "stopped",
                        TurnOutcome::MaxTokens => "token limit",
                        TurnOutcome::Completed => "finished",
                    },
                }
            } else {
                "idle"
            };
            let draft = if draft { " · draft" } else { "" };
            let title = status.name.as_deref().unwrap_or(prompt);
            let cwd = crate::app::footer::workspace(&settings.cwd, None);
            format!("{state}{draft} · {short} · {title} · {cwd} · {location}")
        }
        Ok(Err(err)) => {
            return PickerRow {
                id,
                available: false,
                label: format!("unavailable · {short} · {err} · {location}"),
            };
        }
        Err(_) => {
            return PickerRow {
                id,
                available: false,
                label: format!("not responding · {short} · {location}"),
            };
        }
    };
    PickerRow {
        id,
        label,
        available: true,
    }
}
