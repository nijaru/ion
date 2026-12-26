use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    time::Instant,
};

use ion_agent::{Notice, RuntimeError};
use ion_ai::Effort;
use ion_session::{Entry, ItemKind, Record, Seq, Transcript, TurnId};

use crate::{
    Composer, Frame, FrameScheduler, Paint, ShadowDiff, TermEvent, ToolDisplay, Viewport,
    screen::{RowStatus, WriteStatus, geometry, terminal_size},
    view::{ItemGroup, LiveRows},
};

mod activity;
mod attachment;
mod commands;
mod complete;
mod controls;
mod cursor;
mod dock;
mod footer;
mod frame;
mod history;
mod host;
mod inline;
mod keys;
mod model_list;
mod recall;
mod session;
mod shell;
mod skill;
mod terminal;
#[cfg(test)]
mod tests;
mod turns;
mod usage;

use controls::Surface;
pub use host::{
    CredentialChange, ForkTarget, ModelCatalog, ModelFacts, ModelMeta, ModelOptions, ModelPricing,
    ModelRoute, ModelSave, ModelSwitch, ProviderAccess, ProviderInfo, Reload, SessionRows,
    SessionSwitch, SessionTarget, SkillCommand, StatusOptions, ToolSetting, TreeSource, TreeTarget,
    TuiHost, UNCONFIGURED_PROVIDER, UiPrefs, unavailable_route,
};
#[cfg(windows)]
pub use terminal::{ConsoleInput, ConsoleOutput};
pub use terminal::{TerminalStart, run_terminal, run_terminal_with_host, run_terminal_with_mode};

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("Terminal interrupted (exit {0})")]
    Signal(u8),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    History(#[from] ion_session::JournalError),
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
    Submit {
        intent: Intent,
        text: String,
    },
    Shell(String),
    Interrupt,
    Resume,
    Compact(Option<String>),
    CycleModel {
        backward: bool,
    },
    ScopedModels,
    SaveModels {
        before: Vec<String>,
        models: Vec<String>,
    },
    FindModel(String),
    Model {
        fast: Option<bool>,
        id: String,
        effort: Option<Effort>,
        save: ModelSave,
    },
    Providers(Option<String>),
    AddProvider,
    ShowLogin,
    ShowLogout,
    Login {
        provider: String,
        browse: bool,
    },
    Logout(String),
    EditDraft,
    AttachImage,
    SendImage,
    #[cfg(unix)]
    Suspend,
    Think(Option<Effort>),
    SaveThinking(Option<Effort>),
    SaveUiPrefs(UiPrefs),
    SetTool(ToolSetting, bool),
    SessionInfo,
    SessionName(String),
    Reload,
    New,
    Switch(SessionTarget),
    Fork(ForkTarget),
    Tree(TreeTarget),
    CloneSession,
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
    attachment: Option<attachment::Attachment>,
    drafts: HashMap<(ion_session::SessionId, std::path::PathBuf), Composer>,
    recall: Option<recall::Store>,
    recall_through: Option<Seq>,
    draft_window: crate::list::Window,
    viewport: Viewport,
    drag: Option<history::selection::Drag>,
    copy_notice: Option<&'static str>,
    scheduler: FrameScheduler,
    queued_confirmation: Option<(crate::Key, u64)>,
    size: (u16, u16),
    terminal_size: (u16, u16),
    min_height: Option<u16>,
    mode: Mode,
    previous: Mode,
    expanded: bool,
    next_item: usize,
    inline_start: inline::Start,
    publication: Option<inline::Publication>,
    recent: inline::Recent,
    prev_visible_group: ItemGroup,
    tool_display: ToolDisplay,
    status_options: StatusOptions,
    auto_compact: bool,
    default_fullscreen: bool,
    compaction_hints: bool,
    hints_override: Option<bool>,
    subagents: bool,
    code_exec: bool,
    web_search: bool,
    web_fetch: bool,
    // None means an explicit subset of the group is active.
    file_search: Option<bool>,
    pending_row: Option<inline::PendingRow>,
    live_rows: LiveRows,
    observed: Cursor,
    replay_through: Seq,
    live_stamp: Option<(TurnId, Seq)>,
    live_append: bool,
    active: Option<TurnId>,
    operator: bool,
    settled: Option<TurnId>,
    pending: turns::Pending,
    stop: turns::Stop,
    compacting: bool,
    manual_compact: turns::ManualCompact,
    thinking: bool,
    activity: activity::Activity,
    passive: bool,
    status: Option<String>,
    last_clear: Option<Instant>,
    last_escape: Option<Instant>,
    workspace_notice: Option<String>,
    startup_notice: Option<String>,
    auto_compact_locked: bool,
    subagents_locked: bool,
    code_exec_locked: bool,
    web_search_locked: bool,
    web_fetch_locked: bool,
    file_search_locked: bool,
    session: session::Snapshot,
    usage: usage::SessionUsage,
    menu: Option<commands::Menu>,
    model_scope: Option<Vec<String>>,
    menu_token: u64,
    complete: complete::Complete,
    skill_submit: skill::Submit,
    search: Option<history::Search>,
    /// Detached read-only journal snapshot for full-content transcript Find.
    history: Option<history::Reader>,
    log: Option<history::log::Log>,
    copy: Option<String>,
    live_dirty: bool,
    actions: VecDeque<Action>,
}

impl TuiApp {
    pub fn new(w: u16, h: u16) -> Self {
        let mut app = Self {
            transcript: Transcript::new(),
            composer: Composer::default(),
            attachment: None,
            drafts: HashMap::new(),
            recall: None,
            recall_through: None,
            draft_window: crate::list::Window::default(),
            viewport: Viewport::default(),
            drag: None,
            copy_notice: None,
            scheduler: FrameScheduler::default(),
            queued_confirmation: None,
            size: geometry(w, h),
            terminal_size: terminal_size(w, h),
            min_height: None,
            mode: Mode::Inline,
            previous: Mode::Inline,
            expanded: false,
            next_item: 0,
            inline_start: inline::Start::Header,
            publication: None,
            recent: inline::Recent::default(),
            prev_visible_group: ItemGroup::Other,
            tool_display: ToolDisplay::default(),
            status_options: StatusOptions::default(),
            auto_compact: UiPrefs::default().auto_compact,
            default_fullscreen: false,
            compaction_hints: false,
            hints_override: None,
            subagents: false,
            code_exec: false,
            web_search: false,
            web_fetch: false,
            file_search: Some(false),
            pending_row: None,
            live_rows: LiveRows::default(),
            observed: Cursor::default(),
            replay_through: Seq(0),
            live_stamp: None,
            live_append: false,
            active: None,
            operator: false,
            settled: None,
            pending: turns::Pending::default(),
            stop: turns::Stop::Idle,
            compacting: false,
            manual_compact: turns::ManualCompact::Idle,
            thinking: false,
            activity: activity::Activity::default(),
            passive: false,
            status: None,
            last_clear: None,
            last_escape: None,
            workspace_notice: None,
            startup_notice: None,
            auto_compact_locked: false,
            subagents_locked: true,
            code_exec_locked: true,
            web_search_locked: true,
            web_fetch_locked: true,
            file_search_locked: true,
            session: session::Snapshot::default(),
            usage: usage::SessionUsage::default(),
            menu: None,
            model_scope: None,
            menu_token: 0,
            complete: complete::Complete::default(),
            skill_submit: skill::Submit::default(),
            search: None,
            history: None,
            log: None,
            copy: None,
            live_dirty: false,
            actions: VecDeque::new(),
        };
        app.resize(w, h);
        app
    }

    fn sync_tools(&mut self, session: &ion_agent::Session) {
        // Read one catalog snapshot so every toggle describes the same loadout.
        let mut search = 0;
        self.subagents = false;
        self.code_exec = false;
        self.web_search = false;
        self.web_fetch = false;
        for spec in session.catalog().iter_specs() {
            match spec.name.as_str() {
                "subagent" => self.subagents = true,
                "codemode" => self.code_exec = true,
                "web_search" => self.web_search = true,
                "web_fetch" => self.web_fetch = true,
                name if ion_harness::FILE_SEARCH.contains(&name) => search += 1,
                _ => {}
            }
        }
        self.file_search = match search {
            0 => Some(false),
            n if n == ion_harness::FILE_SEARCH.len() => Some(true),
            _ => None,
        };
    }

    fn ui_prefs(&self) -> UiPrefs {
        UiPrefs {
            group_tools: self.tool_display.grouped,
            inline_diffs: self.tool_display.inline_diffs,
            show_tokens: self.status_options.show_tokens,
            show_cache_hit: self.status_options.show_cache_hit,
            show_ttft: self.status_options.show_ttft,
            show_tps: self.status_options.show_tps,
            show_thinking: self.thinking,
            auto_compact: self.auto_compact,
            default_fullscreen: self.default_fullscreen,
            compaction_hints: self.compaction_hints,
            hints_override: self.hints_override,
            subagents: self.subagents,
            code_exec: self.code_exec,
            web_search: self.web_search,
            web_fetch: self.web_fetch,
            file_search: self.file_search.unwrap_or(false),
        }
    }

    fn apply_ui_prefs(&mut self, prefs: UiPrefs) {
        self.live_dirty |= self.tool_display.grouped != prefs.group_tools;
        self.tool_display = ToolDisplay {
            grouped: prefs.group_tools,
            inline_diffs: prefs.inline_diffs,
        };
        self.status_options = StatusOptions {
            show_tokens: prefs.show_tokens,
            show_cache_hit: prefs.show_cache_hit,
            show_ttft: prefs.show_ttft,
            show_tps: prefs.show_tps,
        };
        self.thinking = prefs.show_thinking;
        self.auto_compact = prefs.auto_compact;
        self.default_fullscreen = prefs.default_fullscreen;
        self.compaction_hints = prefs.compaction_hints;
        self.hints_override = prefs.hints_override;
        self.subagents = prefs.subagents;
        self.code_exec = prefs.code_exec;
        self.web_search = prefs.web_search;
        self.web_fetch = prefs.web_fetch;
        self.scheduler.immediate();
    }

    // Disclosure changes the transcript, never who owns scrolling. Only
    // explicit menus and viewers park a primary-screen conversation.
    fn inline(&self) -> bool {
        self.mode == Mode::Inline && self.menu.is_none()
    }

    fn expanded(&self) -> bool {
        self.expanded || self.mode == Mode::Viewer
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
        self.drag = None;
        self.copy_notice = None;
        if mode != self.mode {
            self.invalidate_selection();
            self.search = None;
            self.log = None;
            self.viewport.leave_hit();
            if mode == Mode::Viewer {
                self.previous = self.mode;
                self.viewport.enter_history();
                self.live_dirty = true;
            } else if self.mode == Mode::Viewer {
                self.viewport.leave_history();
                self.live_dirty = true;
            }
            self.mode = mode;
            self.scheduler.immediate();
        }
    }

    pub fn notice(&mut self, notice: Notice) -> Result<(), TuiError> {
        self.observe(notice, &())
    }

    fn observe(&mut self, notice: Notice, host: &impl TuiHost) -> Result<(), TuiError> {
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
                self.committed(&rec, false, host);
            }
            Notice::Live {
                rev,
                turn: Some(turn),
                tail,
            } if self.observed.turn == Some(turn) && rev == self.observed.rev => {
                self.live(turn, rev, tail);
            }
            Notice::Live { .. } => {}
            Notice::TurnSettled {
                turn, continuation, ..
            } => {
                if self.observed.turn == Some(turn) {
                    self.observed.turn = None;
                }
                self.settle(turn);
                if let Some(next) = continuation {
                    self.activate(next);
                }
            }
            Notice::Compacting(active) => self.set_compacting(active),
            Notice::CompactionFailed(reason) => {
                self.status = Some(format!("Compaction failed: {reason}"));
                self.scheduler.immediate();
            }
            Notice::StreamTiming {
                turn,
                first,
                generation,
            } => {
                if self.observed.turn == Some(turn) {
                    self.usage.pending_timing = Some((first, generation));
                }
            }
            Notice::ContextTokens(tokens) => {
                if let Some(settings) = &mut self.session.settings {
                    settings.context_tokens = Some(tokens);
                    self.scheduler.immediate();
                }
            }
            Notice::Lagged { .. } => {
                self.observed.turn = None;
                self.status = Some("Some session updates were missed".into());
                self.scheduler.immediate();
            }
        }
        Ok(())
    }

    fn resize(&mut self, w: u16, h: u16) {
        self.invalidate_selection();
        let size = terminal_size(w, h);
        if self.terminal_size != size {
            self.min_height = Some(self.min_height.unwrap_or(size.1).min(size.1));
        }
        self.terminal_size = size;
        self.size = geometry(w, h);
        let w = self.size.0;
        // Leave one cell for the caret even after a full row or wide glyph.
        self.composer
            .set_wrap_width(w.saturating_sub(crate::display::margin(w) + 1).max(1));
    }

    pub fn pump<W: Write>(
        &mut self,
        input: &mut VecDeque<TermEvent>,
        now: Instant,
        out: &mut ShadowDiff<W>,
    ) -> Result<Option<Paint>, TuiError> {
        self.pump_input(input, out)?;
        self.render(now, out)
    }

    fn render<W: Write>(
        &mut self,
        now: Instant,
        out: &mut ShadowDiff<W>,
    ) -> Result<Option<Paint>, TuiError> {
        self.render_with_cursor(now, out, || None)
    }

    fn render_with_cursor<W: Write>(
        &mut self,
        now: Instant,
        out: &mut ShadowDiff<W>,
        cursor: impl FnOnce() -> Option<(u16, u16)>,
    ) -> Result<Option<Paint>, TuiError> {
        out.begin_tick();
        out.set_geometry(self.terminal_size);
        if let Some(h) = self.min_height.take() {
            out.invalidate_geometry(h);
        }
        if out.drain()? == WriteStatus::Accepted {
            return Ok(None);
        }
        self.finish_row(out);
        if let Some(text) = self
            .copy
            .take()
            .or_else(|| self.log.as_mut().and_then(history::log::Log::take_copy))
            && out.request_clipboard(&text)? == WriteStatus::Accepted
        {
            self.scheduler.immediate();
            return Ok(None);
        }
        self.acknowledge_selection(out);
        if self.activity.update(
            now,
            self.stopping() || self.compacting || (self.active.is_some() && !self.passive),
        ) {
            self.scheduler.immediate();
        }
        let searching = self.surface() == Surface::Viewer && self.search.is_some();
        if searching && self.search.as_mut().is_some_and(history::Search::ready) {
            self.scheduler.immediate();
        }
        let Some(paint) = self.scheduler.take(now) else {
            return Ok(None);
        };
        self.update_live(paint);
        if searching {
            self.update_search();
        }
        let mut layout = self.dock_layout();
        let surface = if self.inline() {
            let rows = self.size.1 - layout.live.start;
            match out.enter_inline(rows)? {
                WriteStatus::Drained => out.clear_resized_dock(cursor)?,
                status => status,
            }
        } else {
            out.enter_alt(cursor)?
        };
        if surface == WriteStatus::Drained && self.inline() && self.refresh_inline(out) {
            layout = self.dock_layout();
            out.enter_inline(self.size.1 - layout.live.start)?;
        }
        if surface != WriteStatus::Drained || !self.publish(out, layout.preview.hold)? {
            self.scheduler.immediate();
            return Ok(None);
        }
        let frame = out.frame(self.size.0, self.size.1);
        let status = out.paint(self.frame_into(&layout, frame))?;
        self.acknowledge_selection(out);
        if status == WriteStatus::Drained && out.shadow().is_none() {
            self.scheduler.immediate();
            return Ok(None);
        }
        Ok(Some(paint))
    }

    fn committed(&mut self, rec: &Record, replaying: bool, host: &impl TuiHost) {
        if rec.seq <= self.transcript.rev() {
            return;
        }
        let n = self.transcript.items().len();
        let cwd = self.session.settings.as_ref().map(|s| s.cwd.as_path());
        if !self.transcript.apply_in(rec, cwd) {
            return;
        }
        self.viewport.observe_batch(&self.transcript);
        if matches!(
            rec.entry,
            Entry::AssistantCommitted { .. }
                | Entry::TurnEnded { .. }
                | Entry::TurnStarted { .. }
                | Entry::OperatorStarted { .. }
                | Entry::TurnResumed { .. }
        ) {
            self.viewport.commit_live(
                self.transcript
                    .items()
                    .get(n)
                    .or_else(|| self.transcript.items().last()),
                &self.live_rows,
            );
            self.clear_live();
        }
        if matches!(rec.entry, Entry::ToolResult { .. }) {
            self.live_dirty = true;
        }
        self.usage.record(&rec.entry, host);
        match &rec.entry {
            Entry::OperatorStarted { turn, .. } if !replaying && self.active == Some(*turn) => {
                self.operator = true;
            }
            Entry::Compaction { .. } if !replaying => {
                if let Some(s) = &mut self.session.settings {
                    s.context_tokens = None;
                }
            }
            Entry::TurnStopRequested { turn, .. }
                if !replaying
                    && self.active == Some(*turn)
                    && !self.passive
                    && !self.stopping() =>
            {
                self.stop = turns::Stop::Observed;
            }
            _ => {}
        }
        // The terminal remembers accepted input before expansion. Journal
        // replay can seed older history, but must not duplicate live admissions
        // or turn a skill invocation into a stale copy of its body.
        if self.recall.is_some() || self.recall_through.is_some_and(|end| rec.seq > end) {
            self.scheduler.immediate();
            return;
        }
        match &rec.entry {
            Entry::TurnStarted {
                input: msg,
                origin: ion_session::PromptOrigin::User,
                ..
            }
            | Entry::SteerAdmitted { input: msg, .. } => {
                if replaying {
                    self.composer.replay_input(msg.text(), true);
                } else {
                    self.remember_input(msg.text(), true);
                }
            }
            Entry::OperatorStarted { call, .. } => {
                // SDK operators need not be shell calls. Only recall a lossless shell draft.
                if let Some(ItemKind::Operator(text)) =
                    self.transcript.items().get(n).map(|item| &item.kind)
                    && let Some((command, include)) = shell::parse(text)
                    && host.shell_call(command, include).as_ref() == Some(call)
                {
                    if replaying {
                        self.composer.replay_input(text.clone(), false);
                    } else {
                        self.remember_input(text.clone(), false);
                    }
                }
            }
            _ => {}
        }
        self.scheduler.immediate();
    }

    fn set_compacting(&mut self, active: bool) {
        if self.compacting != active {
            self.compacting = active;
            self.activity = activity::Activity::default();
            self.scheduler.immediate();
        }
    }
}
