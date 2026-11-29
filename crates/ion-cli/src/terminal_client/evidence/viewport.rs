//! Detail inspector measurement and alternate-screen painting.
use anyhow::Result;
use ion_core::LiveTranscript;
use ion_terminal::{Screen, TerminalSession};
use ratatui::text::Line;

use super::Source;
use crate::{
    display_text::fit_line,
    terminal_client::{ActiveOperation, Frontend, HistoryViewport, visible_status},
};

pub(in crate::terminal_client) fn draw(
    terminal: &mut TerminalSession,
    screen: &mut Screen,
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    width: u16,
    height: u16,
) -> Result<bool> {
    let (rows, cursor) = modal_rows(ui, operation, width, height);
    Ok(terminal
        .paint_fullscreen(screen, |screen, out| {
            screen.draw_fullscreen(out, &rows, cursor)
        })?
        .is_some())
}

pub(in crate::terminal_client) fn modal_rows(
    ui: &mut Frontend,
    operation: Option<ActiveOperation>,
    width: u16,
    height: u16,
) -> (Vec<Line<'static>>, Option<(usize, u16)>) {
    ui.invalidate_interaction_paint();
    let width = width.max(1) as usize;
    let height = height.max(1) as usize;
    if ui
        .details
        .as_ref()
        .is_some_and(|inspection| inspection.capture.is_some())
    {
        let status = visible_status(ui, operation, width);
        let inspector = ui.details.as_mut().expect("capture owns viewport");
        return (
            inspector.capture_rows(
                width,
                height,
                &ui.keys,
                ui.themes.theme(),
                status.as_deref(),
            ),
            None,
        );
    }
    let inspector = ui.details.as_mut().expect("inspector owns viewport");
    match &inspector.source {
        Source::HistoryPage => {
            let history = ui
                .history_view
                .as_ref()
                .expect("history inspection has a page owner");
            inspector.view.prepare_committed_page(
                history.inspection_items(),
                &history.tool_starts,
                width,
                ui.themes.theme(),
            );
        }
        Source::Recorded(tool) => inspector
            .view
            .prepare_recorded(tool, width, ui.themes.theme()),
        Source::Live => inspector.view.prepare_themed(
            ui.conversation.items(),
            ui.conversation.live().map_or(&[], LiveTranscript::notices),
            ui.conversation.revision(),
            width,
            ui.themes.theme(),
        ),
    }
    let show_controls = ui.gestures.prompt().is_none();
    let inspection_status = ui
        .history_view
        .as_ref()
        .and_then(HistoryViewport::inspection_status);
    let status = inspection_status
        .map(str::to_owned)
        .or_else(|| visible_status(ui, operation, width));
    let status = if ui.question.is_some() {
        Some(status.map_or_else(
            || "Question waiting · close this view to answer".into(),
            |status| format!("{status} · Question waiting · close this view to answer"),
        ))
    } else {
        status
    };
    let status_height = (usize::from(show_controls) + usize::from(status.is_some())).min(height);
    let viewport = height.saturating_sub(status_height);
    let inspector = ui.details.as_mut().expect("inspector owns viewport");
    let content = inspector.view.window_rows(viewport);
    let mut rows = content.cloned().collect::<Vec<_>>();
    if !inspector.view.hunk_aligned() {
        let padding = viewport - rows.len();
        rows.splice(..0, std::iter::repeat_n(Line::raw(""), padding));
    }
    rows.resize_with(height, || Line::raw(""));

    let controls = show_controls.then(|| {
        let inspector = ui.details.as_ref().expect("inspector owns viewport");
        inspector.controls(&ui.keys)
    });
    let mut next_row = viewport;
    for label in controls.iter().chain(status.iter()).take(status_height) {
        if next_row < height {
            rows[next_row] = Line::styled(
                fit_line(label, width),
                ui.themes
                    .theme()
                    .style(crate::presentation_style::Role::Secondary),
            );
            next_row += 1;
        }
    }
    (rows, None)
}
