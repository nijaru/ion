//! Composer inspection has its own source. Committed snapshots are opened on
//! demand; the live source stays attached to in-flight activity.
use std::{num::NonZeroUsize, path::Path};

use anyhow::Result;
use ion_app::SessionControl;
use ion_core::{
    Session, SessionError, ToolEvidence, ToolEvidenceCursor, ToolEvidenceTarget, ToolOccurrence,
    TranscriptActivity, TranscriptActivityIdentity, TranscriptItem,
};
use ion_terminal::KeyEvent;
use ratatui::text::Line;
use uuid::Uuid;

use super::{
    Action, EditorDraft, Frontend, Picker, PickerItem, PickerValue, interaction::InputTarget,
    retained_output, session_io::ReadOutput,
};
use crate::{
    keybindings::{DETAILS, KeyAction, KeyBindings},
    presentation_style::Theme,
    transcript_detail::{DetailView, command_captures, result_contains, tools},
    transcript_render::activity::{activity_subject, state_label},
};

mod viewport;

pub(super) use viewport::draw;
#[cfg(test)]
pub(super) use viewport::modal_rows;

pub(super) struct Inspection {
    pub(super) view: DetailView,
    pub(super) source: Source,
    pub(super) capture: Option<retained_output::View>,
    pending_browse: Option<Uuid>,
}

pub(super) enum Source {
    Live,
    HistoryPage,
    Recorded(Box<ToolEvidence>),
}

impl Inspection {
    pub(super) fn live(view: DetailView) -> Self {
        Self {
            view,
            source: Source::Live,
            capture: None,
            pending_browse: None,
        }
    }

    pub(super) fn page(view: DetailView) -> Self {
        Self {
            view,
            source: Source::HistoryPage,
            capture: None,
            pending_browse: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Position {
    cursor: ToolEvidenceCursor,
    number: NonZeroUsize,
}

impl Inspection {
    pub(super) fn captures(&self) -> &[ion_core::ArtifactRef] {
        match &self.source {
            Source::Recorded(tool) => command_captures(&tool.activity),
            _ => &[],
        }
    }

    fn live_capture(&self) -> Option<ToolOccurrence> {
        if matches!(self.source, Source::Live) {
            self.view.capture_tool()
        } else {
            None
        }
    }

    fn open_capture(&mut self) -> Action {
        let (view, action) = retained_output::View::open(self.captures().len());
        self.capture = Some(view);
        action
    }

    pub(super) fn capture_rows(
        &mut self,
        width: usize,
        height: usize,
        keys: &KeyBindings,
        theme: &Theme,
        status: Option<&str>,
    ) -> Vec<Line<'static>> {
        let Source::Recorded(tool) = &self.source else {
            unreachable!("capture owns a committed tool cut");
        };
        self.capture.as_mut().expect("capture owns viewport").rows(
            width,
            height,
            command_captures(&tool.activity),
            keys,
            theme,
            status,
        )
    }

    pub(super) fn controls(&self, keys: &KeyBindings) -> String {
        let detail = self.view.controls(keys);
        if self.view.child_task().is_some()
            && let Some(key) = keys.bound_hint(KeyAction::ChildTasks)
        {
            format!("{key} /tasks · {detail}")
        } else if self.captures().is_empty() && self.live_capture().is_none() {
            detail
        } else {
            format!(
                "{} browse output · {detail}",
                keys.hint(KeyAction::BrowseOutput)
            )
        }
    }

    pub(super) fn position(&self) -> Option<Position> {
        match &self.source {
            Source::Recorded(tool) => Some(Position {
                cursor: tool.cursor,
                number: tool.number,
            }),
            _ => None,
        }
    }
}

pub(super) enum Select {
    Conversation,
    Latest,
    Number(usize),
    Identity(TranscriptActivityIdentity),
}

impl Select {
    pub(super) fn view<'a>(
        self,
        items: impl Iterator<Item = &'a TranscriptItem>,
    ) -> Result<DetailView, &'static str> {
        let candidates = tools(items);
        let selection = match self {
            Self::Conversation => return Ok(DetailView::new(None)),
            Self::Latest => candidates.enumerate().last(),
            Self::Number(number) => number
                .checked_sub(1)
                .and_then(|index| candidates.enumerate().nth(index)),
            Self::Identity(identity) => candidates
                .enumerate()
                .find(|(_, activity)| activity.identity == identity),
        };
        let (index, activity) =
            selection.ok_or("Tool result not found; use /tools to list tools")?;
        Ok(DetailView::new(Some((
            NonZeroUsize::new(index + 1).expect("one-based tool number"),
            activity.identity,
        ))))
    }
}

pub(super) fn open_latest_output(
    control: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
) -> Result<()> {
    // Direct shell previews are provisional and not in the transcript.
    // Don't send the operator to an unrelated older result mid-command.
    if control
        .state()
        .operation
        .is_some_and(|operation| operation.kind == ion_app::OperationKind::Shell)
    {
        ui.status = "Inspect shell output when the command finishes".into();
        return Ok(());
    }

    enum Output {
        Tool(TranscriptActivityIdentity),
        Shell(ion_core::TranscriptSource),
    }

    let latest = ui.conversation.items().rev().find_map(|item| match item {
        TranscriptItem::ActivityGroup(group) => group
            .activities
            .last()
            .map(|activity| Output::Tool(activity.identity)),
        TranscriptItem::UserShell(shell) => Some(Output::Shell(shell.source)),
        _ => None,
    });
    match latest {
        Some(Output::Tool(identity)) => open(control, ui, Select::Identity(identity)),
        Some(Output::Shell(source)) => {
            // Bind display and capture actions to this exact shell record.
            ui.details = Some(Inspection::live(DetailView::shell(source)));
            Ok(())
        }
        None => {
            ui.status = "No tool or shell output yet".into();
            Ok(())
        }
    }
}

pub(super) fn open(
    control: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    selection: Select,
) -> Result<()> {
    if control.is_busy() {
        ui.open_live_details(selection);
        Ok(())
    } else {
        open_committed(control.session(), ui, selection)
    }
}

pub(super) fn open_committed(
    session: &std::sync::Arc<Session>,
    ui: &mut Frontend,
    selection: Select,
) -> Result<()> {
    let target = match selection {
        Select::Conversation => {
            ui.history_view = Some(super::HistoryViewport::archive());
            ui.details = Some(Inspection::page(DetailView::default()));
            return Ok(());
        }
        Select::Latest => Some(ToolEvidenceTarget::Latest),
        Select::Number(number) => NonZeroUsize::new(number).map(ToolEvidenceTarget::Number),
        Select::Identity(TranscriptActivityIdentity::Tool(occurrence)) => {
            Some(ToolEvidenceTarget::Occurrence(occurrence))
        }
        Select::Identity(TranscriptActivityIdentity::Child { .. }) => None,
    };
    if let Some(target) = target {
        read_tool(ui, session, target, None)
    } else {
        ui.status = "Tool result not found; use /tools to list tools".into();
        Ok(())
    }
}

pub(super) fn adjacent(
    ui: &mut Frontend,
    session: &std::sync::Arc<Session>,
    later: bool,
) -> Result<()> {
    let Some(inspection) = &ui.details else {
        return Ok(());
    };
    let Source::Recorded(tool) = &inspection.source else {
        return Ok(());
    };
    let neighbor = if later {
        tool.number
            .get()
            .checked_add(1)
            .filter(|number| *number <= tool.total)
    } else {
        tool.number.get().checked_sub(1)
    };
    let Some(neighbor) = neighbor.and_then(NonZeroUsize::new) else {
        return Ok(());
    };
    let from = inspection.position();
    read_tool(ui, session, ToolEvidenceTarget::Number(neighbor), from)
}

fn read_tool(
    ui: &mut Frontend,
    session: &std::sync::Arc<Session>,
    target: ToolEvidenceTarget,
    from: Option<Position>,
) -> Result<()> {
    let reader = session.reader()?;
    let target_focus = ui.input_target();
    ui.session_io.start(session, async move {
        let tool = match reader
            .tool_evidence(from.map(|pos| pos.cursor), target)
            .await
        {
            Ok(Some(tool)) => tool,
            Ok(None) => {
                return Ok(ReadOutput::Status(
                    "Tool result not found; use /tools to list tools".into(),
                ));
            }
            Err(SessionError::EntryTooLarge) => {
                return Ok(ReadOutput::Status(
                    "Tool evidence exceeds inspection limit; use /export".into(),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        Ok(ReadOutput::Inspection {
            inspection: Box::new(Inspection {
                view: DetailView::new(Some((tool.number, tool.activity.identity))),
                source: Source::Recorded(Box::new(tool)),
                capture: None,
                pending_browse: None,
            }),
            from,
            target_focus,
        })
    })
}

/// A live inspector can display a committed result without owning a read cut.
/// Resolve the exact command on demand before the retained pager reads bytes.
pub(super) fn browse_live(
    ui: &mut Frontend,
    session: &std::sync::Arc<Session>,
    occurrence: ToolOccurrence,
) -> Result<()> {
    let reader = session.reader()?;
    let id = Uuid::new_v4();
    ui.session_io.start(session, async move {
        let result = reader
            .tool_evidence(None, ToolEvidenceTarget::Occurrence(occurrence))
            .await
            .map(|tool| tool.map(Box::new));
        Ok(ReadOutput::CaptureTool {
            id,
            occurrence,
            result,
        })
    })?;
    let inspection = ui.details.as_mut().expect("live browse owns inspector");
    inspection.pending_browse = Some(id);
    Ok(())
}

pub(super) fn finish_browse(
    ui: &mut Frontend,
    session: &std::sync::Arc<Session>,
    id: Uuid,
    occurrence: ToolOccurrence,
    result: Result<Option<Box<ToolEvidence>>, SessionError>,
) {
    let focused = ui.input_target() == InputTarget::Details;
    let Some(inspection) = ui
        .details
        .as_mut()
        .filter(|inspection| inspection.pending_browse == Some(id))
    else {
        return;
    };
    inspection.pending_browse = None;
    if !focused || inspection.view.selected_tool() != Some(occurrence) {
        return;
    }
    let tool = match result {
        Ok(Some(tool)) if !command_captures(&tool.activity).is_empty() => tool,
        Ok(_) => {
            ui.status = "No retained captures for the selected command".into();
            return;
        }
        Err(error) => {
            ui.status = format!("Cannot read retained output: {error}");
            return;
        }
    };
    inspection.source = Source::Recorded(tool);
    inspection.view.invalidate();
    ui.status.clear();
    if let Action::ReadCapture(step) = inspection.open_capture()
        && let Err(error) = retained_output::start(ui, session, step)
    {
        ui.status = format!("Cannot read retained output: {error:#}");
    }
}

pub(super) fn list(
    control: &SessionControl<EditorDraft>,
    ui: &mut Frontend,
    query: Option<String>,
) -> Result<()> {
    if control.is_busy() {
        let mut items: Vec<_> = tools(ui.conversation.items())
            .enumerate()
            .filter_map(|(index, activity)| {
                matching_item(index + 1, activity, &ui.cwd, query.as_deref(), false)
            })
            .collect();
        items.reverse();
        match picker(items, query.is_some()) {
            Ok(picker) => ui.pickers.open(picker),
            Err(status) => ui.status = status.into(),
        }
        return Ok(());
    }
    let session = control.session();
    let reader = session.reader()?;
    let cwd = ui.cwd.clone();
    let searched = query.is_some();
    ui.session_io.start(session, async move {
        let items = reader
            .fold_committed_tools(Vec::new(), move |items, number, activity| {
                if let Some(item) =
                    matching_item(number.get(), activity, &cwd, query.as_deref(), true)
                {
                    items.push(item);
                }
            })
            .await?;
        Ok(match picker(items, searched) {
            Ok(picker) => ReadOutput::Picker(Box::new(picker)),
            Err(status) => ReadOutput::Status(status.into()),
        })
    })
}

fn matching_item(
    number: usize,
    activity: &TranscriptActivity,
    cwd: &Path,
    query: Option<&str>,
    committed: bool,
) -> Option<PickerItem> {
    if let Some(query) = query
        && !activity
            .result
            .as_ref()
            .is_some_and(|result| result_contains(&result.value, query))
    {
        return None;
    }
    let mut label = format!(
        "{number} · {} · {}",
        activity.name,
        state_label(activity.state)
    );
    if let Some(subject) = activity_subject(activity, cwd) {
        label.push_str(" · ");
        label.push_str(&crate::display_text::fit_line(&subject, 200));
    }
    Some(PickerItem {
        label,
        detail: None,
        value: if committed {
            PickerValue::CommittedTool(activity.identity)
        } else {
            PickerValue::LiveTool(activity.identity)
        },
    })
}

fn picker(items: Vec<PickerItem>, searched: bool) -> Result<Picker, &'static str> {
    if items.is_empty() {
        return Err(if searched {
            "No matching recorded tool output (raw captures not searched)"
        } else {
            "No tools in this session"
        });
    }
    Ok(Picker {
        title: if searched {
            "Recorded tool output"
        } else {
            "Recorded tools"
        },
        query: String::new(),
        selected: 0,
        items,
    })
}

impl Frontend {
    pub(super) fn detail_key(&mut self, key: KeyEvent) -> Action {
        let Some(action) = self.keys.action(DETAILS, key) else {
            return Action::None;
        };
        if key.repeat && action.requires_fresh_press() {
            return Action::None;
        }
        if let Some(inspection) = &mut self.details {
            let count = inspection.captures().len();
            if let Some(capture) = &mut inspection.capture {
                if matches!(action, KeyAction::Cancel | KeyAction::InspectOutput) {
                    inspection.capture = None;
                    self.status.clear();
                    return Action::None;
                }
                return capture.key(action, count);
            }
            if action == KeyAction::ChildTasks {
                return inspection
                    .view
                    .child_task()
                    .map_or(Action::None, Action::ChildTasks);
            }
            if action == KeyAction::BrowseOutput {
                if inspection.pending_browse.is_some() {
                    return Action::None;
                }
                if count > 0 {
                    self.status.clear();
                    return inspection.open_capture();
                }
                if let Some(occurrence) = inspection.live_capture() {
                    return Action::BrowseLiveOutput(occurrence);
                }
                self.status = "No retained captures for this selection".into();
                return Action::None;
            }
        }
        match action {
            KeyAction::Cancel | KeyAction::InspectOutput => {
                if let Some(history) = &mut self.history_view {
                    if let Some(view) = history.restore_archive() {
                        self.details = Some(Inspection::page(view));
                        return Action::None;
                    }
                    if history.is_archive() {
                        self.history_view = None;
                    } else {
                        history.close_inspection();
                    }
                }
                self.details = None;
                if self.pickers.active().is_none() {
                    self.status = "Details closed".into();
                }
            }
            KeyAction::Earlier | KeyAction::Later
                if self
                    .details
                    .as_ref()
                    .and_then(Inspection::position)
                    .is_some() =>
            {
                return Action::InspectAdjacent(action == KeyAction::Later);
            }
            KeyAction::Earlier | KeyAction::Later
                if let Some(history) = &mut self.history_view
                    && history.archive_at_page()
                    && self.details.as_ref().is_some_and(|inspection| {
                        inspection.view.at_page_edge(action == KeyAction::Later)
                    }) =>
            {
                history.turn_archive_page(action == KeyAction::Later);
            }
            KeyAction::InspectEntry => {
                if let Some(history) = &mut self.history_view
                    && let Some(inspection) = &mut self.details
                {
                    history.expand_archive(&mut inspection.view);
                }
            }
            KeyAction::SaveOutput => return Action::SaveOutput,
            KeyAction::Copy => {
                if self
                    .details
                    .as_ref()
                    .and_then(|details| details.view.copy_evidence())
                    .is_some()
                {
                    return Action::CopyDetail;
                }
                self.status = "No selected tool evidence; open /tool N to copy".into();
            }
            _ => {
                if let Some(details) = &mut self.details {
                    let selected = details.view.selected_tool();
                    details.view.navigate(action);
                    if details.view.selected_tool() != selected {
                        details.pending_browse = None;
                    }
                }
            }
        }
        Action::None
    }
}
