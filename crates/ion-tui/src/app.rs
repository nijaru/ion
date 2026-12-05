use std::{collections::VecDeque, io::Write, time::Instant};

use ion_core::{Entry, ItemKind, LiveTail, Record, Seq, Transcript, TurnId};
use ion_runtime::{Notice, RuntimeError};
use ion_wire::{ContentPart, Effort, Usage};

use crate::{
    Composer, Frame, FrameScheduler, Paint, ShadowDiff, Style, TermEvent, Viewport,
    screen::{RowStatus, WriteStatus, geometry, terminal_size},
    view::{Compact, LiveRows},
};

mod commands;
mod controls;
mod cursor;
mod footer;
mod frame;
mod host;
mod inline;
mod terminal;
#[cfg(test)]
mod tests;
pub use host::{ModelRoute, TuiHost};
pub use terminal::{run_terminal, run_terminal_with_host, run_terminal_with_mode};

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
    Resume,
    Compact(Option<String>),
    Models,
    Model(String),
    Think(Option<Effort>),
    New,
    Sessions,
    Switch(String),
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
    terminal_size: (u16, u16),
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
    compacting: bool,
    passive: bool,
    follow_ups: VecDeque<String>,
    status: Option<String>,
    footer: footer::Footer,
    usage: Option<Usage>,
    menu: Option<commands::Menu>,
    live_dirty: bool,
    actions: VecDeque<Action>,
}

impl TuiApp {
    pub fn new(w: u16, h: u16) -> Self {
        let mut app = Self {
            transcript: Transcript::new(),
            composer: Composer::default(),
            viewport: Viewport::default(),
            scheduler: FrameScheduler::default(),
            size: geometry(w, h),
            terminal_size: terminal_size(w, h),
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
            compacting: false,
            passive: false,
            follow_ups: VecDeque::new(),
            status: None,
            footer: footer::Footer::default(),
            usage: None,
            menu: None,
            live_dirty: false,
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
                if rec.seq.0 > self.transcript.rev().0.saturating_add(1) {
                    return Err(
                        std::io::Error::other("committed history has a revision gap").into(),
                    );
                }
                self.observed.record(&rec);
                if let Some(turn) = self.observed.turn {
                    self.activate(turn);
                }
                self.committed(&rec, false);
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
            Notice::Compacting(active) => self.set_compacting(active),
            Notice::ContextTokens(tokens) => {
                if let Some(settings) = &mut self.footer.settings {
                    settings.context_tokens = Some(tokens);
                    self.usage = None;
                    self.scheduler.immediate();
                }
            }
            Notice::Lagged { .. } => {
                self.observed.turn = None;
                self.clear_live();
                self.status = Some("Some session updates were missed".into());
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
            TermEvent::PasteAborted => {
                self.status = Some("Paste discarded".into());
                true
            }
            TermEvent::PasteTooLarge => {
                self.status = Some("Paste exceeded 1 MiB limit and was discarded".into());
                true
            }
            TermEvent::MouseWheel(n) if self.mode != Mode::Inline => {
                self.scroll(isize::from(n) * 3);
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
        let size = terminal_size(w, h);
        self.resized |= self.terminal_size != size;
        self.terminal_size = size;
        self.size = geometry(w, h);
        let w = self.size.0;
        self.composer.set_wrap_width(if w > 2 { w - 2 } else { w });
    }

    pub fn next_action(&mut self) -> Option<Action> {
        self.actions.pop_front().or_else(|| {
            if self.active.is_none() && !self.compacting && !self.stopping {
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
        if live.active_tools != old.active_tools {
            self.live_dirty = true;
            self.scheduler.immediate();
        }
        self.transcript.set_live(live);
        self.scheduler.stream();
    }

    fn clear_live(&mut self) {
        self.transcript.set_live(LiveTail::default());
        self.live_stamp = None;
        self.live_append = false;
        self.live_geometry = None;
        self.live_dirty = false;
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
        for _ in 0..FrameScheduler::INPUT_BATCH {
            let Some(event) = input.pop_front() else {
                break;
            };
            let menu = self.menu.is_some();
            let moved = menu && matches!(event, TermEvent::Key(crate::Key::Up | crate::Key::Down));
            self.step(event, None)?;
            if moved
                || self.actions.back().is_some_and(|action| {
                    matches!(
                        action,
                        Action::Models | Action::Sessions | Action::New | Action::Switch(_)
                    )
                })
            {
                break;
            }
        }
        Ok(())
    }

    fn render<W: Write>(
        &mut self,
        now: Instant,
        out: &mut ShadowDiff<W>,
    ) -> Result<Option<Paint>, TuiError> {
        out.begin_tick();
        out.set_geometry(self.terminal_size);
        if std::mem::take(&mut self.resized) {
            out.invalidate_geometry();
        }
        if out.drain()? == WriteStatus::Accepted {
            return Ok(None);
        }
        self.finish_row(out);
        if let Some(menu) = &mut self.menu {
            menu.picker.acknowledge(out);
        }
        let Some(paint) = self.scheduler.take(now) else {
            return Ok(None);
        };
        self.update_live(paint);
        if !self.sync_surface(out)? || !self.publish(out)? {
            self.scheduler.immediate();
            return Ok(None);
        }
        let status = out.paint(self.frame())?;
        if let Some(menu) = &mut self.menu {
            menu.picker.acknowledge(out);
        }
        if status == WriteStatus::Drained && out.shadow().is_none() {
            self.scheduler.immediate();
            return Ok(None);
        }
        Ok(Some(paint))
    }

    fn committed(&mut self, rec: &Record, replaying: bool) {
        if rec.seq <= self.transcript.rev() {
            return;
        }
        let n = self.transcript.items().len();
        if !self.transcript.apply(rec) {
            return;
        }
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
            Entry::AssistantCommitted {
                usage: Some(usage), ..
            } => self.usage = Some(*usage),
            Entry::Compaction { .. } => self.usage = None,
            Entry::TurnStarted { turn, .. } | Entry::TurnResumed { turn, .. } => {
                self.activate(*turn)
            }
            // Live settlement follows any manual compaction scheduled by the ended turn.
            Entry::TurnEnded { turn, .. } if replaying => self.settle(*turn),
            Entry::TurnStopRequested { turn, .. } if self.active == Some(*turn) => {
                self.stopping = !self.passive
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
            let _ = self.composer.remember(text);
        }
        self.scheduler.immediate();
    }

    fn restore(&mut self, text: String, reason: &str) {
        let detail = if self.composer.text().is_empty() {
            self.composer.insert(&text);
            "Prompt restored"
        } else if let Err(text) = self.composer.remember(text) {
            self.composer.prepend(text);
            "Prompt restored above draft"
        } else {
            "Prompt saved in history (↑ to recall)"
        };
        self.status = Some(format!("{detail} · {reason}"));
    }

    fn restore_queue(&mut self) -> &'static str {
        let status = match self.follow_ups.len() {
            0 => return "Stopped",
            1 => "Stopped — queued prompt restored",
            _ => "Stopped — queued prompts restored",
        };
        let text = self.follow_ups.drain(..).collect::<Vec<_>>().join("\n\n");
        self.composer.prepend(text);
        status
    }

    fn set_compacting(&mut self, active: bool) {
        if self.compacting != active {
            self.compacting = active;
            self.scheduler.immediate();
        }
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
            self.passive = false;
            self.stopping = false;
            self.scheduler.immediate();
        }
    }
}
