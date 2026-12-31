use ion_agent::{CommandState, ManagedCommand, SessionClient};
#[cfg(test)]
use uuid::Uuid;

use super::{Choice, Menu, MenuScreen, PickerRow, TuiApp, prompts::preview};

fn summary(job: &ManagedCommand, text: &str) -> String {
    let state = match job.state {
        CommandState::Running => "running",
        CommandState::Collecting => "in use",
        CommandState::Stopping => "stopping",
        CommandState::Finished => "awaiting collection",
    };
    preview(format!("{state} · "), text, 0)
}

fn jobs(session: &SessionClient, idle: bool) -> Vec<PickerRow<Choice>> {
    let mut commands = session.commands();
    // Keep pending stops and results that can't yet be collected behind usable controls.
    commands.sort_by_key(|job| match job.state {
        CommandState::Stopping => true,
        CommandState::Finished => !idle,
        CommandState::Running | CommandState::Collecting => false,
    });
    let mut rows: Vec<_> = commands
        .into_iter()
        .map(|job| PickerRow {
            id: Choice::Job(job.id),
            label: summary(&job, job.label.as_deref().unwrap_or("via tool")),
            available: true,
        })
        .collect();
    Choice::distinguish(&mut rows);
    rows
}

fn controls(job: &ManagedCommand, idle: bool) -> Vec<PickerRow<Choice>> {
    let id = job.id;
    let mut rows = Vec::new();
    let mut add = |id, label: &str| {
        rows.push(PickerRow {
            available: idle || matches!(id, Choice::StopJob(_)),
            id,
            label: label.into(),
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

impl Menu {
    pub(super) fn job_count(&self) -> usize {
        self.all_rows
            .partition_point(|row| matches!(row.id, Choice::Job(_)))
    }

    fn refresh_jobs(&mut self, rows: Vec<PickerRow<Choice>>, opening: bool) -> bool {
        // Only the live prefix changes. A receipt is never a control token.
        let n = self.job_count();
        if self.all_rows[..n] == rows {
            return false;
        }
        self.all_rows.splice(..n, rows);
        if opening {
            self.filter(None);
        } else {
            // A collected selection must not fall through to the next command.
            self.picker.replace(self.matching_rows());
        }
        true
    }
}

impl TuiApp {
    pub(in crate::app) fn refresh_commands(&mut self, session: &SessionClient, opening: bool) {
        let idle = !self.busy();
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let MenuScreen::Job {
            id,
            detail: current,
        } = &mut menu.screen
        else {
            if matches!(menu.screen, MenuScreen::Commands)
                && menu.refresh_jobs(jobs(session, idle), opening)
            {
                self.session.scheduler.immediate();
            }
            return;
        };
        let (rows, detail) = match session.commands().into_iter().find(|job| job.id == *id) {
            None => (vec![], Some("Already collected · Esc to return".into())),
            Some(job) => {
                let tail = job.tail.trim_end();
                let tail = if tail.is_empty() {
                    job.label.as_deref().unwrap_or("No output yet")
                } else {
                    tail
                };
                let start = tail.char_indices().rev().nth(42).map_or(0, |(i, _)| i);
                let detail = format!(
                    "{} · {:06x}",
                    summary(&job, &tail[start..]),
                    id.as_u128() & 0xffffff
                );
                (controls(&job, idle), Some(detail))
            }
        };
        if *current != detail {
            *current = detail;
            self.session.scheduler.immediate();
        }
        if menu.all_rows != rows {
            menu.all_rows = rows;
            menu.picker.replace(menu.all_rows.clone());
            if matches!(
                menu.picker.selected().map(|row| &row.id),
                Some(Choice::StopJob(_))
            ) {
                menu.picker.clear_selection();
            }
            self.session.scheduler.immediate();
        }
    }
}

#[test]
fn empty_input_sends_a_blank_line_not_eof() {
    let mut app = TuiApp::new(80, 24);
    let id = Uuid::nil();
    app.open_menu(
        MenuScreen::ControlInput,
        vec![PickerRow {
            id: Choice::SendLine(id),
            label: "reader".into(),
            available: true,
        }],
        None,
    );
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    app.key(crate::Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::Interact {
            id,
            input: Some("\n".into())
        })
    );
}

#[test]
fn discarded_stdin_paste_cannot_send_the_prefix() {
    let mut app = TuiApp::new(80, 24);
    app.open_menu(
        MenuScreen::ControlInput,
        vec![PickerRow {
            id: Choice::SendLine(Uuid::nil()),
            label: "reader".into(),
            available: true,
        }],
        None,
    );
    app.key(crate::Key::Char('x'));
    let mut out = crate::ShadowDiff::new(Vec::new());
    for paste in [
        crate::TermEvent::PasteTooLarge,
        crate::TermEvent::PasteAborted,
        crate::TermEvent::Paste("invalid\nline".into()),
    ] {
        app.step(paste, None).unwrap();
        app.step(crate::TermEvent::Paste(String::new()), None)
            .unwrap();
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.key(crate::Key::Enter);
        assert_eq!(app.next_action(), None);
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(menu.query, "x");
        assert!(menu.warning.is_some());
    }
    app.step(crate::TermEvent::Paste("y".into()), None).unwrap();
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(crate::Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::Interact {
            id: Uuid::nil(),
            input: Some("xy\n".into())
        })
    );
}

#[test]
fn collected_command_loses_focus_even_if_another_matches_the_filter() {
    let command = |id| PickerRow {
        id: Choice::Job(Uuid::from_u128(id)),
        label: "reader".into(),
        available: true,
    };
    let selected = |menu: &Menu| menu.picker.selected().map(|row| row.id.clone());
    let mut app = TuiApp::new(80, 24);
    app.review_commands();
    let menu = app.session.menu.as_mut().unwrap();
    menu.refresh_jobs(vec![command(1), command(2)], true);
    menu.paste("reader");
    menu.input(crate::Key::Down);
    assert_eq!(selected(menu), Some(command(2).id));
    menu.refresh_jobs(vec![command(2)], false);
    assert_eq!(selected(menu), Some(command(2).id));
    menu.refresh_jobs(vec![command(3)], false);
    assert_eq!(menu.picker.len(), 1);
    assert_eq!(selected(menu), None);
    menu.input(crate::Key::Down);
    assert_eq!(selected(menu), Some(command(3).id));
}
