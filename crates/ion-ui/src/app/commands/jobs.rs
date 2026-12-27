use ion_agent::{CommandState, ManagedCommand, SessionClient};

use super::{Choice, MenuKind, PickerRow, TuiApp, prompts::preview};

fn state(job: &ManagedCommand) -> &'static str {
    match job.state {
        CommandState::Running => "running",
        CommandState::Collecting => "in use",
        CommandState::Stopping => "stopping",
        CommandState::Finished => "awaiting collection",
    }
}

fn jobs(session: &SessionClient) -> Vec<PickerRow<Choice>> {
    session
        .commands()
        .into_iter()
        .map(|job| {
            let id = job.id.to_string();
            let label = format!("{}  {} · ", &id[id.len() - 8..], state(&job));
            PickerRow {
                id: Choice::Job(job.id),
                label: preview(label, job.label.as_deref().unwrap_or("via tool"), 0),
                available: true,
            }
        })
        .collect()
}

fn controls(job: &ManagedCommand) -> Vec<PickerRow<Choice>> {
    let id = job.id;
    let mut rows = Vec::new();
    let mut add = |id, label: &str| {
        rows.push(PickerRow {
            id,
            label: label.into(),
            available: true,
        })
    };
    if job.state == CommandState::Finished {
        add(Choice::Collect(id), "Collect result locally");
    }
    if job.state == CommandState::Running {
        add(Choice::SendLine(id), "Send a line of input");
        add(Choice::CloseInput(id), "Close stdin");
    }
    if matches!(job.state, CommandState::Running | CommandState::Collecting) {
        add(Choice::StopJob(id), "Request stop");
    }
    rows
}

impl TuiApp {
    pub(in crate::app) fn show_jobs(&mut self, session: &SessionClient) {
        self.open_menu(MenuKind::Jobs, jobs(session), None);
    }

    pub(in crate::app) fn refresh_jobs(&mut self, session: &SessionClient) {
        let Some(menu) = &mut self.menu else { return };
        let (rows, detail) = match menu.kind {
            MenuKind::Jobs => (jobs(session), None),
            MenuKind::Job(id) => {
                // The selected job may be collected while the menu is open.
                // Never substitute the neighbor at its old row index.
                let job = session.commands().into_iter().find(|j| j.id == id);
                match job {
                    None => (vec![], Some("Already collected · Esc to return".into())),
                    Some(job) => {
                        let tail = job.tail.trim_end();
                        let start = tail.char_indices().rev().nth(42).map_or(0, |(i, _)| i);
                        let detail =
                            preview(format!("{id} · {}  ", state(&job)), &tail[start..], 0);
                        (controls(&job), Some(detail))
                    }
                }
            }
            _ => return,
        };
        if menu.detail != detail {
            menu.detail = detail;
            self.scheduler.immediate();
        }
        if menu.all_rows != rows {
            let selected = menu.picker.selected().map(|row| row.id.clone());
            menu.all_rows = rows;
            menu.filter(selected);
            self.scheduler.immediate();
        }
    }
}
