//! Human controls over Host custody. No client-owned task lifecycle or cache.
use anyhow::{Context, Result};
use ion_app::{BackgroundJobStatus, BackgroundOwner, BackgroundRunSnapshot};
use ion_terminal::{KeyEvent, Screen, TerminalSession};
use ratatui::text::Line;

use crate::tool_output::delegation::TaskTarget;

use super::{
    Action, ActiveOperation, Frontend, Picker, PickerValue, dock::Dock, picker::PickerItem,
};

mod render;
use render::{activity, end_label, result, state, status};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskChoice {
    Open(uuid::Uuid),
    Progress(uuid::Uuid),
    Result(uuid::Uuid),
    Stop(uuid::Uuid),
    Remove(uuid::Uuid),
    List,
}

pub(super) fn from_details(ui: &Frontend) -> bool {
    ui.task_return.is_some()
}

pub(super) fn jump(ui: &mut Frontend, owner: Option<&BackgroundOwner>, target: TaskTarget) {
    debug_assert!(ui.details.is_some() && !from_details(ui));
    ui.task_return = Some(std::mem::take(&mut ui.pickers));
    let jobs = owner.map(BackgroundOwner::jobs).unwrap_or_default();
    ui.pickers.open(focused(&jobs, target));
}

fn focused(jobs: &[BackgroundJobStatus], target: TaskTarget) -> Picker {
    if let TaskTarget::Run(child) = target
        && let Some(selected) = jobs
            .iter()
            .position(|job| job.id == child.run && job.child == child.session)
    {
        return task_list(jobs, selected);
    }
    let title = match target {
        TaskTarget::Run(_) => "Child run not retained",
        TaskTarget::Unidentified => "No child run ID available",
    };
    unavailable(title, !jobs.is_empty())
}

fn unavailable(title: &'static str, has_tasks: bool) -> Picker {
    Picker {
        title,
        query: String::new(),
        selected: 0,
        items: has_tasks
            .then(|| PickerItem {
                label: "Browse retained tasks".into(),
                detail: None,
                value: PickerValue::Task(TaskChoice::List),
            })
            .into_iter()
            .collect(),
    }
}

pub(super) fn key(ui: &mut Frontend, key: KeyEvent) -> Action {
    let choice = ui.pickers.key(key, &ui.keys);
    if choice.is_none() {
        restore_if_closed(ui);
    }
    choice.map_or(Action::None, Action::Pick)
}

pub(super) fn restore_if_closed(ui: &mut Frontend) {
    if ui.pickers.active().is_none()
        && let Some(previous) = ui.task_return.take()
    {
        ui.pickers = previous;
    }
}

pub(super) fn draw(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    width: u16,
    height: u16,
) -> Result<bool> {
    let dock = Dock::prepare(ui, operation, None, &[], width as usize, height as usize);
    let cursor = dock.cursor.map(|(row, col)| (row + dock.body_rows, col));
    let mut rows = vec![Line::default(); dock.body_rows];
    rows.extend(dock.rows);
    let Some(receipt) = terminal.paint_fullscreen(screen, |screen, out| {
        screen.draw_fullscreen(out, &rows, cursor)
    })?
    else {
        return Ok(false);
    };
    dock.paint.observe(ui, receipt);
    Ok(true)
}

pub(super) fn apply(ui: &mut Frontend, owner: &BackgroundOwner, choice: TaskChoice) -> Result<()> {
    match choice {
        TaskChoice::List => open(ui, owner),
        TaskChoice::Open(id) => ui.pickers.open(action_picker(owner, id)?),
        TaskChoice::Progress(id) => show_report(ui, status(&owned(owner, id)?)),
        TaskChoice::Result(id) => show_report(ui, result(&owned(owner, id)?)?),
        TaskChoice::Stop(id) => {
            owner.request_stop(id)?;
            ui.status =
                "Stop requested; cleanup must still finish. Effects are not rolled back.".into();
            if !from_details(ui) {
                ui.print(ui.status.clone());
            }
            ui.pickers.open(action_picker(owner, id)?);
        }
        TaskChoice::Remove(id) => {
            let report = owner
                .take(id)
                .context("task is still finishing or is no longer retained")?;
            let run = match report {
                Ok(run) => run,
                Err(failure) => {
                    show_report(ui, result(&failure.run)?);
                    return Err(failure.error.into());
                }
            };
            ui.status = "Removed from task list; saved Session facts remain".into();
            show_report(ui, format!("{}\n\n{}", result(&run)?, ui.status));
        }
    }
    Ok(())
}

fn show_report(ui: &mut Frontend, text: String) {
    if from_details(ui) {
        ui.pickers.open(Picker {
            title: "Task report",
            query: String::new(),
            selected: 0,
            items: vec![PickerItem {
                label: "Back to task list".into(),
                detail: Some(text),
                value: PickerValue::Task(TaskChoice::List),
            }],
        });
    } else {
        ui.print(text);
    }
}

fn owned(owner: &BackgroundOwner, id: uuid::Uuid) -> Result<BackgroundRunSnapshot> {
    owner
        .run(id)
        .context("task is no longer retained by this application")
}

fn item(job: &BackgroundJobStatus) -> PickerItem {
    PickerItem {
        label: format!(
            "Task {} · {}{} · {}/{}",
            &job.id.to_string()[..8],
            state(job.joined, job.progress.as_ref()),
            job.end.as_ref().map_or_else(
                || {
                    if job.error.is_some() {
                        " · failure observed".into()
                    } else if job.joined {
                        " · outcome unknown".into()
                    } else {
                        String::new()
                    }
                },
                |end| format!(" · {}", end_label(end))
            ),
            job.model.provider,
            job.model.model
        ),
        detail: Some({
            let mut text = String::new();
            if let Some(error) = &job.error {
                text.push_str(&format!("Error: {error}\n"));
            }
            text.push_str(&format!(
                "Task {}\nChild Session {}\nParent Session {}\nChild Session file: {}\n",
                job.id,
                job.child,
                job.parent,
                job.path.display(),
            ));
            text.push_str(
                &job.progress
                    .as_ref()
                    .map_or_else(|| "No live activity observed".into(), activity),
            );
            text
        }),
        value: PickerValue::Task(TaskChoice::Open(job.id)),
    }
}

fn task_list(jobs: &[BackgroundJobStatus], selected: usize) -> Picker {
    Picker {
        title: "Background tasks",
        query: String::new(),
        selected,
        items: jobs.iter().map(item).collect(),
    }
}

fn open(ui: &mut Frontend, owner: &BackgroundOwner) {
    let jobs = owner.jobs();
    if jobs.is_empty() {
        if from_details(ui) {
            ui.pickers
                .open(unavailable("No retained background tasks", false));
        } else {
            ui.pickers.close();
            ui.status = "No retained background tasks".into();
        }
    } else {
        ui.pickers.open(task_list(&jobs, 0));
    }
}

fn action_picker(owner: &BackgroundOwner, id: uuid::Uuid) -> Result<Picker> {
    let job = owner
        .jobs()
        .into_iter()
        .find(|job| job.id == id)
        .context("task is no longer retained by this application")?;
    Ok(actions(&job))
}

fn actions(job: &BackgroundJobStatus) -> Picker {
    let id = job.id;
    let label = format!(
        "Task {} · {} · {}/{}",
        &id.to_string()[..8],
        state(job.joined, job.progress.as_ref()),
        job.model.provider,
        job.model.model
    );
    let mut items = vec![PickerItem {
        label: "Show progress and details".into(),
        detail: Some(label.clone()),
        value: PickerValue::Task(TaskChoice::Progress(id)),
    }];
    if job.joined {
        items.push(PickerItem {
            label: "Show result".into(),
            detail: Some(label),
            value: PickerValue::Task(TaskChoice::Result(id)),
        });
        items.push(PickerItem { label: "Remove finished task from list".into(),
            detail: Some("Releases the retained result and any returned guidance; shows them once more. Saved Session facts remain, not uncommitted inputs. This does not undo effects.".into()),
            value: PickerValue::Task(TaskChoice::Remove(id)) });
    } else if !job.progress.as_ref().is_some_and(|p| p.stopping) {
        items.push(PickerItem { label: "Stop task".into(),
            detail: Some("Requests cancellation only. Cleanup must still finish; effects are not rolled back.".into()),
            value: PickerValue::Task(TaskChoice::Stop(id)) });
    }
    items.push(PickerItem {
        label: "Back to task list".into(),
        detail: None,
        value: PickerValue::Task(TaskChoice::List),
    });
    Picker {
        title: "Task actions",
        query: String::new(),
        selected: 0,
        items,
    }
}

/// Refresh presentation from Host observations, preserving the selected identity,
/// never an index that could silently retarget a stop/remove action.
pub(super) fn refresh(ui: &mut Frontend, owner: &BackgroundOwner) {
    let Some(picker) = ui.pickers.active() else {
        return;
    };
    let Some(PickerValue::Task(first)) = picker.items.first().map(|item| &item.value) else {
        return;
    };

    let next = match first {
        TaskChoice::Open(_) => {
            let jobs = owner.jobs();
            if from_details(ui)
                && let Some(PickerValue::Task(TaskChoice::Open(id))) = ui.pickers.selected_value()
                && !jobs.iter().any(|job| job.id == *id)
            {
                ui.pickers
                    .open(unavailable("Child run not retained", !jobs.is_empty()));
                return;
            }
            if jobs.is_empty() {
                open(ui, owner);
                return;
            }
            task_list(&jobs, 0)
        }
        TaskChoice::Progress(id) => match action_picker(owner, *id) {
            Ok(picker) => picker,
            Err(_) => {
                if from_details(ui) {
                    ui.pickers.open(unavailable(
                        "Task is no longer retained",
                        !owner.jobs().is_empty(),
                    ));
                } else {
                    open(ui, owner);
                    ui.status = "Task is no longer retained".into();
                }
                return;
            }
        },
        _ => return,
    };
    let mut next = next;
    refresh_selection(&mut next, picker);
    ui.pickers.open(next);
}

fn refresh_selection(next: &mut Picker, previous: &Picker) {
    let selected = previous
        .matches(false, None)
        .get(previous.selected)
        .and_then(|index| {
            if let PickerValue::Task(choice) = previous.items[*index].value {
                Some(choice)
            } else {
                None
            }
        });
    next.query.clone_from(&previous.query);
    let matching = next.matches(false, None);
    if let Some(index) = matching.iter().position(|index| {
        matches!(next.items[*index].value, PickerValue::Task(choice) if Some(choice) == selected)
    }) {
        next.selected = index;
    } else {
        // A completion can turn a filtered Stop into Remove. A fresh render
        // alone must not reinterpret that intent as releasing an unread result.
        if matching.first().is_some_and(|index| matches!(next.items[*index].value,
            PickerValue::Task(TaskChoice::Stop(_) | TaskChoice::Remove(_)))) {
            next.query.clear(); // Unfiltered first choices only open/read views.
        }
        next.selected = 0;
    }
}

const USAGE: &str = "use /tasks [status|result|cancel|acknowledge UUID] or /tasks steer UUID TEXT";

pub(super) fn command(ui: &mut Frontend, owner: &BackgroundOwner, args: &str) -> Result<()> {
    if args.is_empty() {
        open(ui, owner);
        return Ok(());
    }
    let (action, rest) = args.split_once(char::is_whitespace).context(USAGE)?;
    if action == "steer" {
        let (id, text) = rest
            .trim_start()
            .split_once(char::is_whitespace)
            .context(USAGE)?;
        let id = id.parse::<uuid::Uuid>().context("use the full task UUID")?;
        let text = text.trim_start();
        anyhow::ensure!(!text.is_empty(), "provide guidance after the task UUID");
        let request = ion_core::RequestKey::new(
            "ion.terminal.task".into(),
            uuid::Uuid::now_v7().to_string(),
        )?;
        let input = ion_ai::Message::user_input(text.into(), []);
        let report = owner
            .try_steer(id, &request, &input)
            .context("Task guidance was not queued")?;
        let disposition = match report.status {
            ion_app::SteeringStatus::Queued => "queued, not yet committed",
            ion_app::SteeringStatus::Committed { .. } => "committed",
            ion_app::SteeringStatus::Returned { .. } => "returned, not delivered",
            ion_app::SteeringStatus::Unknown => "delivery unknown; do not replay",
        };
        ui.status = format!("Task guidance {disposition} · see /tasks status {id}");
        ui.print(ui.status.clone());
        return Ok(());
    }
    let child = rest.trim().parse::<uuid::Uuid>()?;
    let choice = match action {
        "status" => TaskChoice::Progress(child),
        "result" => TaskChoice::Result(child),
        "cancel" => TaskChoice::Stop(child),
        "acknowledge" => TaskChoice::Remove(child),
        _ => anyhow::bail!(USAGE),
    };
    apply(ui, owner, choice)
}

#[cfg(test)]
mod tests;
