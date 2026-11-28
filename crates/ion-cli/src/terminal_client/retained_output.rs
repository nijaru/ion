//! Retained command captures are a subview of one committed tool inspection.
use std::sync::Arc;

use anyhow::Result;
use ion_core::{ArtifactRef, Session, SessionError, ToolCapturePage, TranscriptActivityIdentity};
use ratatui::text::Line;
use uuid::Uuid;

use super::{Action, Frontend, evidence::Source, session_io::ReadOutput};
use crate::{
    display_text::{Wrapping, fit_line, layout, pack_controls, push_wrapped},
    keybindings::{KeyAction, KeyBindings},
    presentation_style::{Role, Theme},
};

pub(super) enum View {
    Choose(usize),
    Read(Box<Reader>),
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    First,
    Previous,
    Next,
}

impl View {
    pub(super) fn open(count: usize) -> (Self, Action) {
        if count == 1 {
            Self::read(0)
        } else {
            (Self::Choose(0), Action::None)
        }
    }

    fn read(index: usize) -> (Self, Action) {
        (
            Self::Read(Box::new(Reader {
                index,
                ..Reader::default()
            })),
            Action::ReadCapture(Step::First),
        )
    }

    pub(super) fn key(&mut self, action: KeyAction, count: usize) -> Action {
        match self {
            Self::Choose(selected) => match action {
                KeyAction::DetailUp => *selected = selected.saturating_sub(1),
                KeyAction::DetailDown => *selected = (*selected + 1).min(count.saturating_sub(1)),
                KeyAction::InspectEntry => {
                    let (view, action) = Self::read(*selected);
                    *self = view;
                    return action;
                }
                _ => {}
            },
            Self::Read(reader) => match action {
                KeyAction::BrowseOutput if count > 1 => *self = Self::Choose(reader.index),
                KeyAction::InspectEntry if reader.page.is_none() => {
                    return Action::ReadCapture(Step::First);
                }
                KeyAction::Earlier => return Action::ReadCapture(Step::Previous),
                KeyAction::Later => return Action::ReadCapture(Step::Next),
                KeyAction::SaveOutput => return Action::SaveOutput,
                KeyAction::DetailUp => reader.scroll(-1),
                KeyAction::DetailDown => reader.scroll(1),
                KeyAction::PageUp => reader.scroll(-reader.screenful()),
                KeyAction::PageDown => reader.scroll(reader.screenful()),
                KeyAction::DetailStart => reader.scroll(isize::MIN),
                KeyAction::DetailEnd => reader.scroll(isize::MAX),
                _ => {}
            },
        }
        Action::None
    }

    pub(super) fn selected(&self) -> Option<usize> {
        match self {
            Self::Read(reader) => Some(reader.index),
            Self::Choose(_) => None,
        }
    }

    pub(super) fn scroll(&mut self, movement: isize) {
        if let Self::Read(reader) = self {
            reader.scroll(movement);
        }
    }

    pub(super) fn rows(
        &mut self,
        width: usize,
        height: usize,
        captures: &[ArtifactRef],
        keys: &KeyBindings,
        theme: &Theme,
        status: Option<&str>,
    ) -> Vec<Line<'static>> {
        let wrap = |text: &str| {
            let mut rows = Vec::new();
            push_wrapped(&mut rows, text, width);
            rows
        };
        let chrome = theme.style(Role::Secondary);
        match self {
            Self::Choose(selected) => {
                let controls = format!(
                    "Choose retained output · {}/{} select · {} open · {} back",
                    keys.hint(KeyAction::DetailUp),
                    keys.hint(KeyAction::DetailDown),
                    keys.hint(KeyAction::InspectEntry),
                    keys.hint(KeyAction::Cancel),
                );
                let mut rows = pack_controls(&controls, width)
                    .into_iter()
                    .map(|row| Line::styled(row, chrome))
                    .collect::<Vec<_>>();
                rows.truncate(height.saturating_sub(1));
                let slots = height - rows.len();
                let start = (*selected + 1).saturating_sub(slots);
                rows.extend(captures.iter().enumerate().skip(start).take(slots).map(
                    |(index, capture)| {
                        let mark = if index == *selected { "›" } else { " " };
                        Line::raw(fit_line(
                            &format!("{mark} {} {}", index + 1, summary(capture)),
                            width,
                        ))
                    },
                ));
                rows.resize_with(height, Line::default);
                rows
            }
            Self::Read(reader) => {
                let capture = &captures[reader.index];
                let header = match &reader.page {
                    Some(page) => format!(
                        "{} · bytes {}..{} of {} · {}",
                        capture.label,
                        page.offset,
                        page.end,
                        capture.bytes,
                        completeness(capture),
                    ),
                    None => summary(capture),
                };
                let mut top = pack_controls(&header, width);
                if reader.pending.is_some() {
                    top.extend(wrap("Reading retained bytes…"));
                }
                if let Some(error) = &reader.error {
                    top.extend(wrap(error));
                }
                let mut controls = format!(
                    "{}/{} bytes · {}/{} scroll · {} save · {} back",
                    keys.hint(KeyAction::Earlier),
                    keys.hint(KeyAction::Later),
                    keys.hint(KeyAction::DetailUp),
                    keys.hint(KeyAction::DetailDown),
                    keys.hint(KeyAction::SaveOutput),
                    keys.hint(KeyAction::Cancel),
                );
                if captures.len() > 1 {
                    controls.push_str(&format!(
                        " · {} streams",
                        keys.hint(KeyAction::BrowseOutput)
                    ));
                }
                if reader.page.is_none() && reader.pending.is_none() {
                    controls.push_str(&format!(" · {} retry", keys.hint(KeyAction::InspectEntry)));
                }
                let mut bottom = pack_controls(&controls, width);
                if let Some(status) = status {
                    bottom.extend(wrap(status));
                }
                top.truncate(height);
                bottom.truncate(height.saturating_sub(top.len() + 1));
                let viewport = height - top.len() - bottom.len();
                let mut rows = top
                    .into_iter()
                    .map(|row| Line::styled(row, chrome))
                    .collect::<Vec<_>>();
                rows.extend(reader.rows(width, viewport));
                rows.resize_with(height - bottom.len(), Line::default);
                rows.extend(bottom.into_iter().map(|row| Line::styled(row, chrome)));
                rows
            }
        }
    }
}

fn summary(capture: &ArtifactRef) -> String {
    format!(
        "{} · {} bytes · {}",
        capture.label,
        capture.bytes,
        completeness(capture)
    )
}

fn completeness(capture: &ArtifactRef) -> &'static str {
    if capture.complete {
        "complete"
    } else {
        "partial"
    }
}

#[derive(Default)]
pub(super) struct Reader {
    index: usize,
    previous: Vec<u64>,
    pending: Option<Pending>,
    page: Option<Page>,
    error: Option<String>,
    anchor: (usize, usize),
    viewport: usize,
    measured: Option<Measured>,
}

struct Pending {
    id: Uuid,
    step: Step,
}

impl Reader {
    fn offset(&self, step: Step) -> Option<u64> {
        if self.pending.is_some() {
            return None;
        }
        match step {
            Step::First if self.page.is_none() => Some(0),
            Step::First => None,
            Step::Previous => self.previous.last().copied(),
            Step::Next => self.page.as_ref()?.next,
        }
    }

    fn finish(&mut self, id: Uuid, result: Result<ToolCapturePage, SessionError>) {
        let Some(pending) = self.pending.take_if(|pending| pending.id == id) else {
            return;
        };
        match result {
            Ok(result) => {
                match pending.step {
                    Step::First => {}
                    Step::Previous => {
                        self.previous.pop();
                    }
                    Step::Next => self
                        .previous
                        .extend(self.page.as_ref().map(|page| page.offset)),
                }
                self.page = Some(Page::new(result));
                self.anchor = (0, 0);
                self.measured = None;
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Cannot read retained output · {error}")),
        }
    }

    fn screenful(&self) -> isize {
        self.viewport.saturating_sub(2).max(1) as isize
    }

    fn scroll(&mut self, movement: isize) {
        if let Some(measured) = &self.measured {
            let top = measured.top(self.anchor, self.viewport);
            let next = top
                .saturating_add_signed(movement)
                .min(measured.last_top(self.viewport));
            self.anchor = measured.rows[next].0;
        }
    }

    fn rows(&mut self, width: usize, viewport: usize) -> impl Iterator<Item = Line<'static>> + '_ {
        self.viewport = viewport;
        if let Some(page) = &self.page
            && self
                .measured
                .as_ref()
                .is_none_or(|measured| measured.width != width)
        {
            self.measured = Some(Measured::new(&page.text, width));
        }
        let anchor = self.anchor;
        self.measured.iter().flat_map(move |measured| {
            let top = measured.top(anchor, viewport);
            measured
                .rows
                .iter()
                .skip(top)
                .take(viewport)
                .map(|(_, line)| line.clone())
        })
    }
}

struct Page {
    offset: u64,
    end: u64,
    next: Option<u64>,
    text: String,
}

impl Page {
    fn new(result: ToolCapturePage) -> Self {
        let page = result.page;
        let text = page.utf8_prefix().filter(|text| !text.contains('\0'));
        let end = page.offset + text.map_or(page.bytes.len(), str::len) as u64;
        let text = match text {
            Some("") => "Empty capture".into(),
            Some(text) => text.replace(
                [
                    '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}',
                    '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
                ],
                "�",
            ),
            None => {
                "Binary or non-UTF-8 bytes on this page. Save output for the exact bytes.".into()
            }
        };
        Self {
            offset: page.offset,
            end,
            next: (end < result.capture.bytes).then_some(end),
            text,
        }
    }
}

struct Measured {
    width: usize,
    rows: Vec<((usize, usize), Line<'static>)>,
}

impl Measured {
    fn new(text: &str, width: usize) -> Self {
        // At very narrow widths one tab can span several rows at the same byte.
        let mut last = None;
        let rows = layout(text, width, Wrapping::Literal)
            .into_iter()
            .map(|row| {
                let start = row.units.first().map_or(row.end, |unit| unit.source.start);
                let continuation = last
                    .filter(|(byte, _)| *byte == start)
                    .map_or(0, |(_, index)| index + 1);
                let position = (start, continuation);
                last = Some(position);
                let text = row.units.iter().map(|unit| unit.text).collect::<String>();
                (position, Line::raw(text))
            })
            .collect();
        Self { width, rows }
    }

    fn last_top(&self, height: usize) -> usize {
        self.rows.len().saturating_sub(height.max(1))
    }

    fn top(&self, anchor: (usize, usize), height: usize) -> usize {
        self.rows
            .partition_point(|(start, _)| *start <= anchor)
            .saturating_sub(1)
            .min(self.last_top(height))
    }
}

pub(super) fn start(ui: &mut Frontend, session: &Arc<Session>, step: Step) -> Result<()> {
    let Some(inspection) = &mut ui.details else {
        return Ok(());
    };
    let Source::Recorded(tool) = &inspection.source else {
        return Ok(());
    };
    let TranscriptActivityIdentity::Tool(occurrence) = tool.activity.identity else {
        return Ok(());
    };
    let Some(View::Read(view)) = &mut inspection.capture else {
        return Ok(());
    };
    let Some(offset) = view.offset(step) else {
        return Ok(());
    };

    let lane = session.reader()?;
    let cursor = tool.cursor;
    let index = view.index;
    let id = Uuid::new_v4();
    ui.session_io.start(session, async move {
        let result = lane
            .tool_capture_page(cursor, occurrence, index, offset)
            .await;
        Ok(ReadOutput::Capture { id, result })
    })?;
    view.error = None;
    view.pending = Some(Pending { id, step });
    ui.status.clear();
    Ok(())
}

pub(super) fn finish(ui: &mut Frontend, id: Uuid, result: Result<ToolCapturePage, SessionError>) {
    if let Some(View::Read(reader)) = ui
        .details
        .as_mut()
        .and_then(|inspection| inspection.capture.as_mut())
    {
        reader.finish(id, result);
    }
}

#[cfg(test)]
mod tests;
