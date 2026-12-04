use std::{collections::VecDeque, io::Write, time::Instant};

use ion_core::{Entry, ItemKind, LiveTail, Record, Seq, Transcript, TurnId};
use ion_runtime::{Notice, RuntimeError};
use ion_wire::ContentPart;

use crate::{
    Composer, Frame, FrameScheduler, Key, Paint, ShadowDiff, Style, TermEvent, Viewport,
    screen::{RowStatus, WriteStatus},
    view::{Compact, LiveRows},
};

mod frame;
mod inline;
mod terminal;
#[cfg(test)]
mod tests;
pub use terminal::{run_terminal, run_terminal_with_mode};

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    History(#[from] ion_core::JournalError),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    #[default]
    Inline,
    Viewer,
    Fullscreen,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Action {
    Submit { intent: Intent, text: String },
    Interrupt,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    Start,
    Steer(TurnId),
    FollowUp,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    turn: Option<TurnId>,
    rev: Seq,
}

pub struct TuiApp {
    transcript: Transcript,
    composer: Composer,
    viewport: Viewport,
    scheduler: FrameScheduler,
    size: (u16, u16),
    resized: bool,
    mode: Mode,
    previous: Mode,
    surface: Option<Mode>,
    dock: u16,
    next_item: usize,
    header_consumed: bool,
    compact: Option<Compact>,
    pending_row: Option<(bool, Option<usize>)>,
    live_rows: LiveRows,
    observed: Cursor,
    live_stamp: Option<(TurnId, Seq)>,
    live_append: bool,
    live_geometry: Option<(u16, bool)>,
    active: Option<TurnId>,
    settled: Option<TurnId>,
    stopping: bool,
    follow_ups: VecDeque<String>,
    status: Option<&'static str>,
    actions: VecDeque<Action>,
}

impl TuiApp {
    pub fn new(w: u16, h: u16) -> Self {
        let mut app = Self {
            transcript: Transcript::new(),
            composer: Composer::default(),
            viewport: Viewport::default(),
            scheduler: FrameScheduler::default(),
            size: (w.max(1), h.max(1)),
            resized: false,
            mode: Mode::Inline,
            previous: Mode::Inline,
            surface: None,
            dock: 0,
            next_item: 0,
            header_consumed: false,
            compact: None,
            pending_row: None,
            live_rows: LiveRows::default(),
            observed: Cursor::default(),
            live_stamp: None,
            live_append: false,
            live_geometry: None,
            active: None,
            settled: None,
            stopping: false,
            follow_ups: VecDeque::new(),
            status: None,
            actions: VecDeque::new(),
        };
        app.resize(w, h);
        app
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn composer(&self) -> &Composer {
        &self.composer
    }

    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    pub fn set_mode(&mut self, mode: Mode) {
        if mode != self.mode {
            self.previous = self.mode;
            self.mode = mode;
            self.scheduler.immediate();
        }
    }

    pub fn notice(&mut self, notice: Notice) -> Result<(), TuiError> {
        match notice {
            Notice::Committed(rec) => {
                self.observed.record(&rec);
                if let Some(turn) = self.observed.turn {
                    self.activate(turn);
                }
                self.committed(&rec);
            }
            Notice::Live(live) => {
                if let Some(turn) = self.observed.turn {
                    self.live(turn, self.observed.rev, live);
                }
            }
            Notice::TurnSettled { turn, .. } => {
                if self.observed.turn == Some(turn) {
                    self.observed.turn = None;
                }
                self.settle(turn);
            }
            Notice::Lagged { .. } => {
                self.observed.turn = None;
                self.clear_live();
                self.status = Some("Some session updates were missed");
                self.scheduler.immediate();
            }
        }
        Ok(())
    }

    pub fn step(&mut self, event: TermEvent, notice: Option<Notice>) -> Result<(), TuiError> {
        if let Some(notice) = notice {
            self.notice(notice)?;
        }
        let changed = match event {
            TermEvent::Key(key) => self.key(key),
            TermEvent::Paste(text) if self.mode != Mode::Viewer => {
                self.composer.insert(&text);
                true
            }
            TermEvent::Resize(w, h) => {
                self.resize(w, h);
                true
            }
            _ => false,
        };
        if changed {
            self.scheduler.immediate();
        }
        Ok(())
    }

    fn resize(&mut self, w: u16, h: u16) {
        let size = (w.max(1), h.max(1));
        self.resized |= self.size != size;
        self.size = size;
        self.composer.set_wrap_width(if w > 2 { w - 2 } else { w });
    }

    pub fn next_action(&mut self) -> Option<Action> {
        self.actions.pop_front().or_else(|| {
            if self.active.is_none() {
                self.follow_ups.pop_front().map(|text| Action::Submit {
                    intent: Intent::FollowUp,
                    text,
                })
            } else {
                None
            }
        })
    }

    pub fn admitted(&mut self, turn: TurnId) {
        self.activate(turn);
    }

    fn live(&mut self, turn: TurnId, rev: Seq, live: LiveTail) {
        let stamp = (turn, rev);
        if self.active != Some(turn)
            || rev < self.transcript.rev()
            || self.live_stamp.is_some_and(|old| old > stamp)
        {
            return;
        }
        let old = self.transcript.live();
        self.live_append &= self.live_stamp == Some(stamp)
            && live.text.starts_with(&old.text)
            && live.reasoning.starts_with(&old.reasoning);
        self.live_stamp = Some(stamp);
        self.transcript.set_live(live);
        self.scheduler.stream();
    }

    fn clear_live(&mut self) {
        self.transcript.set_live(LiveTail::default());
        self.live_stamp = None;
        self.live_append = false;
        self.live_geometry = None;
        self.live_rows = LiveRows::default();
        self.viewport.clear_live();
    }

    pub fn pump<W: Write>(
        &mut self,
        input: &mut VecDeque<TermEvent>,
        now: Instant,
        out: &mut ShadowDiff<W>,
    ) -> Result<Option<Paint>, TuiError> {
        self.input(input)?;
        self.render(now, out)
    }

    fn input(&mut self, input: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
        for event in input.drain(..input.len().min(FrameScheduler::INPUT_BATCH)) {
            self.step(event, None)?;
        }
        Ok(())
    }

    fn render<W: Write>(
        &mut self,
        now: Instant,
        out: &mut ShadowDiff<W>,
    ) -> Result<Option<Paint>, TuiError> {
        out.begin_tick();
        out.set_geometry(self.size);
        if std::mem::take(&mut self.resized) {
            out.invalidate_geometry();
        }
        if out.drain()? == WriteStatus::Accepted {
            return Ok(None);
        }
        self.finish_row(out);
        if !self.sync_surface(out)? || !self.publish(out)? {
            return Ok(None);
        }
        let Some(paint) = self.scheduler.take(now) else {
            return Ok(None);
        };
        let status = out.paint(self.frame(paint))?;
        if status == WriteStatus::Drained && out.shadow().is_none() {
            self.scheduler.immediate();
            return Ok(None);
        }
        Ok(Some(paint))
    }

    fn key(&mut self, key: Key) -> bool {
        match key {
            Key::Ctrl('c') => self.actions.push_back(Action::Interrupt),
            Key::Ctrl('d') if self.composer.text().is_empty() => {
                self.actions.push_back(Action::Exit)
            }
            Key::Ctrl('o') if self.mode == Mode::Viewer => self.set_mode(self.previous),
            Key::Ctrl('o') => self.set_mode(Mode::Viewer),
            Key::Escape if self.mode == Mode::Viewer => self.set_mode(self.previous),
            Key::ToggleFullscreen => {
                let mode = if self.mode == Mode::Fullscreen {
                    Mode::Inline
                } else {
                    Mode::Fullscreen
                };
                self.set_mode(mode);
            }
            Key::Enter | Key::AltEnter if self.mode != Mode::Viewer => {
                if !self.composer.text().trim().is_empty() {
                    let text = self.composer.take();
                    let intent = match self.active {
                        Some(_) if key == Key::AltEnter => Intent::FollowUp,
                        Some(turn) => Intent::Steer(turn),
                        None => Intent::Start,
                    };
                    self.status = None;
                    self.actions.push_back(Action::Submit { intent, text });
                }
            }
            Key::PageUp | Key::PageDown if self.mode != Mode::Inline => {
                let h = self.history_height();
                let n = isize::try_from(h.max(1)).unwrap_or(isize::MAX);
                self.scroll(if key == Key::PageUp { -n } else { n });
            }
            Key::Up | Key::Down if self.mode == Mode::Viewer => {
                self.scroll(if key == Key::Up { -1 } else { 1 });
            }
            Key::End if self.mode == Mode::Viewer => self.viewport.follow(),
            _ if self.mode != Mode::Viewer => return self.composer.key(key),
            _ => return false,
        }
        true
    }

    fn scroll(&mut self, by: isize) {
        self.viewport.set_geometry(self.size.0, true);
        let h = self.history_height();
        self.viewport.scroll(
            self.transcript.items(),
            self.live_rows.slices().iter().map(|rows| rows.len()).sum(),
            h,
            by,
        );
    }

    fn history_height(&mut self) -> usize {
        let h = usize::from(self.size.1);
        if self.mode == Mode::Viewer {
            h
        } else {
            h.saturating_sub(1 + self.composer.visible_rows(h.div_ceil(2)))
        }
    }

    fn committed(&mut self, rec: &Record) {
        if rec.seq <= self.transcript.rev() {
            return;
        }
        let n = self.transcript.items().len();
        self.transcript.apply(rec);
        if matches!(
            rec.entry,
            Entry::AssistantCommitted { .. }
                | Entry::ModelAborted { .. }
                | Entry::TurnEnded { .. }
                | Entry::TurnStarted { .. }
                | Entry::TurnResumed { .. }
        ) {
            self.clear_live();
        }
        match &rec.entry {
            Entry::TurnStarted { turn, .. } | Entry::TurnResumed { turn, .. } => {
                self.activate(*turn)
            }
            Entry::TurnEnded { turn, .. } => self.settle(*turn),
            Entry::TurnStopRequested { turn, .. } if self.active == Some(*turn) => {
                self.stopping = true
            }
            _ => {}
        }
        if let Some(item) = self.transcript.items().get(n)
            && let ItemKind::User(msg) | ItemKind::Steer(msg) = &item.kind
        {
            let text = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.composer.remember(text);
        }
        self.scheduler.immediate();
    }

    fn restore(&mut self, text: String, status: &'static str) {
        if self.composer.text().is_empty() {
            self.composer.insert(&text);
        } else {
            self.composer.remember(text);
        }
        self.status = Some(status);
    }

    fn activate(&mut self, turn: TurnId) {
        if self.settled.is_none_or(|id| id.0 < turn.0)
            && self.active.is_none_or(|id| id.0 <= turn.0)
        {
            self.active = Some(turn);
        }
    }

    fn settle(&mut self, turn: TurnId) {
        if self.settled.is_none_or(|id| id.0 < turn.0) {
            self.settled = Some(turn);
        }
        if self.active == Some(turn) {
            self.active = None;
            self.stopping = false;
        }
    }
}

impl Cursor {
    fn record(&mut self, rec: &Record) {
        if rec.seq <= self.rev {
            return;
        }
        use Entry::*;
        self.turn = match rec.entry {
            TurnStarted { turn, .. }
            | TurnResumed { turn, .. }
            | SteerAdmitted { turn, .. }
            | AssistantCommitted { turn, .. }
            | ModelAborted { turn, .. }
            | ToolIntent { turn, .. }
            | ToolResult { turn, .. }
            | TurnStopRequested { turn, .. } => Some(turn),
            TurnEnded { .. } => None,
            Compaction { .. } => self.turn,
        };
        self.rev = rec.seq;
    }
}
