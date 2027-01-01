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
    screen::{PublicationStatus, WriteStatus, geometry, terminal_size},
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
    AgentChange, AgentOption, CredentialChange, Destination, EffortChoice, ForkTarget,
    ModelCatalog, ModelFacts, ModelMeta, ModelOptions, ModelPricing, ModelSave, ProfileChange,
    ProviderAccess, ProviderInfo, SessionRows, SkillCommand, StatusOptions, Task, ToolSetting,
    TreeSource, TreeTarget, TuiHost, UiPrefs,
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
    SaveDefaultModel {
        id: String,
        before: Option<String>,
    },
    SaveSpeed(bool),
    Model {
        id: String,
        owner: ExpectedOwner,
        options: ModelOptions,
    },
    Agents,
    Agent(String, Option<String>),
    ConfigureAgent(String, AgentChange, [u8; 32]),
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
    SetSearch(ion_harness::config::SearchSettings),
    StopJob(uuid::Uuid),
    Interact {
        id: uuid::Uuid,
        input: Option<String>,
    },
    SessionInfo,
    SessionName(String),
    Reload,
    Navigate(Navigation),
    DiscardAndNavigate(Navigation),
    Exit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Navigation {
    Open(Option<ion_harness::SessionTarget>),
    Handoff(Destination, Option<String>),
    Fork(ForkTarget),
    Tree(TreeTarget),
    CloneSession,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    Start,
    FollowUp,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    turn: Option<TurnId>,
    rev: Seq,
}

pub struct TuiApp {
    ui: UiState,
    session: SessionState,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DraftOwner {
    binding: ion_session::sqlite::HistoryBinding,
    rev: Seq,
    digest: [u8; 32],
}

// The terminal and workspace outlive any one attached conversation.
struct UiState {
    size: (u16, u16),
    terminal_size: (u16, u16),
    reflow_width: Option<u16>,
    min_size: Option<(u16, u16)>,
    mode: Mode,
    previous: Mode,
    inline_start: inline::Start,
    program_resume: Option<ion_tui::screen::ProgramResume>,
    repeat_guard: Option<(crate::Key, Instant)>,

    composer: Composer,
    drafts: HashMap<DraftOwner, Composer>,
    status: Option<String>,

    tool_display: ToolDisplay,
    status_options: StatusOptions,
    thinking: bool,
    auto_compact: bool,
    default_fullscreen: bool,
    compaction_hints: bool,
    hints_override: Option<bool>,

    catalog: ion_agent::CatalogHandle,
    editable_tools: Vec<ToolSetting>,
    search_settings: Option<ion_harness::SearchStatus>,
    auto_compact_locked: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExpectedOwner {
    Native,
    Connection([u8; 32]),
    Peer(Option<String>),
}

impl ExpectedOwner {
    fn from_peer(peer: Option<String>) -> Self {
        peer.map_or(Self::Native, |id| Self::Peer(Some(id)))
    }

    fn catalog(
        id: &str,
        agents: &std::collections::BTreeSet<String>,
        owners: &std::collections::BTreeMap<String, String>,
        facts: &model_list::Facts,
    ) -> Self {
        match id.split_once('/') {
            Some((provider, _)) if agents.contains(provider) => {
                Self::Peer(owners.get(provider).cloned())
            }
            _ => facts
                .get(id)
                .and_then(|f| f.connection)
                .map_or(Self::Native, Self::Connection),
        }
    }

    fn matches(&self, owner: Option<&str>) -> bool {
        match self {
            Self::Native | Self::Connection(_) => owner.is_none(),
            Self::Peer(None) => owner.is_some(),
            Self::Peer(Some(id)) => owner == Some(id.as_str()),
        }
    }
}

// Replaced as a unit on handoff. No projection, pending action or
// confirmation from the previous session may apply to the new one.
#[derive(Default)]
struct SessionState {
    snapshot: session::Snapshot,
    transcript: Transcript,
    viewport: Viewport,
    usage: usage::SessionUsage,
    observed: Cursor,
    replay_through: Seq,
    recall: Option<recall::Store>,
    recall_through: Option<Seq>,

    scheduler: FrameScheduler,
    live_rows: LiveRows,
    live_stamp: Option<(TurnId, Seq)>,
    live_append: bool,
    live_dirty: bool,
    expanded: bool,
    next_item: usize,
    publication: Option<inline::Publication>,
    pending_unit: Option<inline::PendingUnit>,
    recent: inline::Recent,
    prev_visible_group: ItemGroup,

    active: Option<TurnId>,
    task_pending: bool,
    operator: bool,
    settled: Option<TurnId>,
    pending: turns::Pending,
    stop: turns::Stop,
    compacting: bool,
    manual_compact: turns::ManualCompact,
    activity: activity::Activity,
    passive: bool,
    actions: VecDeque<Action>,

    attachment: Option<attachment::Attachment>,
    decision: Option<commands::decision::Prompt>,
    draft_window: crate::list::Window,
    complete: complete::Complete,
    menu: Option<commands::Menu>,
    menu_token: u64,
    model_scope: Option<Vec<String>>,
    queued_confirmation: Option<(crate::Key, u64)>,
    armed: Option<controls::Confirmation>,
    stalled_paste: bool,
    discarded_in_overlay: bool,

    pointer_frame: Option<history::selection::PointerFrame>,
    drag: Option<history::selection::Drag>,
    copy_notice: Option<&'static str>,
    copy: Option<String>,
    search: Option<history::Search>,
    /// Detached read-only journal snapshot for full-content transcript Find.
    history: Option<history::Reader>,
    log: Option<history::log::Log>,

    // Actionable failures outlive ordinary command feedback.
    warning: Option<String>,
    workspace_notice: Option<String>,
    startup_notice: Option<String>,
}

impl UiState {
    fn new(w: u16, h: u16) -> Self {
        let mut ui = Self {
            size: geometry(w, h),
            terminal_size: terminal_size(w, h),
            reflow_width: None,
            min_size: None,
            mode: Mode::Inline,
            previous: Mode::Inline,
            inline_start: inline::Start::Header,
            program_resume: None,
            repeat_guard: None,
            composer: Composer::default(),
            drafts: HashMap::new(),
            status: None,
            tool_display: ToolDisplay::default(),
            status_options: StatusOptions::default(),
            thinking: false,
            auto_compact: UiPrefs::default().auto_compact,
            default_fullscreen: false,
            compaction_hints: false,
            hints_override: None,
            catalog: Default::default(),
            editable_tools: Vec::new(),
            search_settings: None,
            auto_compact_locked: false,
        };
        ui.wrap_draft();
        ui
    }

    // Leave room for both the caret row and footer after tmux reflows
    // a wide, short pane. Allow a trailing blank below the footer.
    fn draft_width(&self) -> u16 {
        let (w, h) = self.size;
        match self.reflow_width {
            Some(cols) if self.mode == Mode::Inline => {
                w.min(cols.saturating_mul((h.saturating_sub(1) / 2).max(1)))
            }
            _ => w,
        }
    }

    fn wrap_draft(&mut self) {
        let w = self.draft_width();
        // Leave one cell for the caret even after a full row or wide glyph.
        self.composer
            .set_wrap_width(w.saturating_sub(crate::display::margin(w) + 1).max(1));
    }
}

impl TuiApp {
    pub fn new(w: u16, h: u16) -> Self {
        Self {
            ui: UiState::new(w, h),
            session: SessionState::default(),
        }
    }

    fn reset_session(&mut self) {
        self.session = SessionState::default();
        self.ui.inline_start = self.ui.inline_start.next_session();
        // The terminal may have resized while this draft was parked.
        self.ui.wrap_draft();
    }

    fn ui_prefs(&self) -> UiPrefs {
        UiPrefs {
            group_tools: self.ui.tool_display.grouped,
            inline_diffs: self.ui.tool_display.inline_diffs,
            show_tokens: self.ui.status_options.show_tokens,
            show_cache_hit: self.ui.status_options.show_cache_hit,
            show_ttft: self.ui.status_options.show_ttft,
            show_tps: self.ui.status_options.show_tps,
            show_thinking: self.ui.thinking,
            auto_compact: self.ui.auto_compact,
            default_fullscreen: self.ui.default_fullscreen,
            compaction_hints: self.ui.compaction_hints,
            hints_override: self.ui.hints_override,
        }
    }

    fn apply_ui_prefs(&mut self, prefs: UiPrefs) {
        self.session.live_dirty |= self.ui.tool_display.grouped != prefs.group_tools;
        self.ui.tool_display = ToolDisplay {
            grouped: prefs.group_tools,
            inline_diffs: prefs.inline_diffs,
        };
        self.ui.status_options = StatusOptions {
            show_tokens: prefs.show_tokens,
            show_cache_hit: prefs.show_cache_hit,
            show_ttft: prefs.show_ttft,
            show_tps: prefs.show_tps,
        };
        self.ui.thinking = prefs.show_thinking;
        self.ui.auto_compact = prefs.auto_compact;
        self.ui.default_fullscreen = prefs.default_fullscreen;
        self.ui.compaction_hints = prefs.compaction_hints;
        self.ui.hints_override = prefs.hints_override;
        self.session.scheduler.immediate();
    }

    // Disclosure changes the transcript, never who owns scrolling. Only
    // explicit menus and viewers park a primary-screen conversation.
    fn inline(&self) -> bool {
        self.ui.mode == Mode::Inline && self.session.menu.is_none()
    }

    fn expanded(&self) -> bool {
        self.session.expanded || self.ui.mode == Mode::Viewer
    }

    pub fn mode(&self) -> Mode {
        self.ui.mode
    }

    pub fn composer(&self) -> &Composer {
        &self.ui.composer
    }

    pub fn transcript(&self) -> &Transcript {
        &self.session.transcript
    }

    pub fn viewport(&self) -> &Viewport {
        &self.session.viewport
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.session.drag = None;
        self.session.copy_notice = None;
        if mode != self.ui.mode {
            self.disarm();
            self.invalidate_selection();
            self.session.search = None;
            self.session.log = None;
            self.session.viewport.leave_hit();
            if mode == Mode::Viewer {
                self.ui.previous = self.ui.mode;
                self.session.viewport.enter_history();
                self.session.live_dirty = true;
            } else if self.ui.mode == Mode::Viewer {
                self.session.viewport.leave_history();
                self.session.live_dirty = true;
            }
            self.ui.mode = mode;
            self.ui.wrap_draft();
            self.session.scheduler.immediate();
        }
    }

    pub fn notice(&mut self, notice: Notice) -> Result<(), TuiError> {
        self.observe(notice, &())
    }

    fn observe(&mut self, notice: Notice, host: &impl TuiHost) -> Result<(), TuiError> {
        match notice {
            Notice::Committed(rec) => {
                if rec.seq.0 > self.session.transcript.rev().0.saturating_add(1) {
                    return Err(
                        std::io::Error::other("committed history has a revision gap").into(),
                    );
                }
                self.session.observed.record(&rec);
                if let Some(turn) = self.session.observed.turn {
                    self.activate(turn);
                }
                self.committed(&rec, false, host);
            }
            Notice::Live {
                rev,
                turn: Some(turn),
                tail,
            } if self.session.observed.turn == Some(turn) && rev == self.session.observed.rev => {
                self.live(turn, rev, tail);
            }
            Notice::Live { .. } => {}
            Notice::TurnSettled {
                turn, continuation, ..
            } => {
                if self.session.observed.turn == Some(turn) {
                    self.session.observed.turn = None;
                }
                self.settle(turn);
                if let Some(next) = continuation {
                    self.activate(next);
                }
            }
            Notice::Compacting(active) => self.set_compacting(active),
            Notice::CompactionFailed(reason) => {
                self.session.warning = Some(format!("Compaction failed: {reason}"));
                self.session.scheduler.immediate();
            }
            Notice::StreamTiming {
                turn,
                first,
                generation,
            } => {
                if self.session.observed.turn == Some(turn) {
                    self.session.usage.pending_timing = Some((first, generation));
                }
            }
            Notice::ContextTokens(tokens) => {
                if let Some(settings) = &mut self.session.snapshot.settings {
                    settings.context_tokens = Some(tokens);
                    self.session.scheduler.immediate();
                }
            }
            Notice::Lagged { .. } => {
                self.session.observed.turn = None;
                self.session.warning = Some("Some session updates were missed".into());
                self.session.scheduler.immediate();
            }
        }
        Ok(())
    }

    fn resize(&mut self, w: u16, h: u16) {
        self.invalidate_selection();
        let size = terminal_size(w, h);
        if self.ui.terminal_size != size {
            let (w, h) = self.ui.min_size.unwrap_or(size);
            self.ui.min_size = Some((w.min(size.0), h.min(size.1)));
        }
        self.ui.terminal_size = size;
        self.ui.size = geometry(w, h);
        self.reflow_request();
        self.ui.wrap_draft();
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

    fn search_ready(&mut self) -> bool {
        self.surface() == Surface::Viewer
            && self
                .session
                .search
                .as_mut()
                .is_some_and(history::Search::ready)
    }

    fn render_with_cursor<W: Write>(
        &mut self,
        now: Instant,
        out: &mut ShadowDiff<W>,
        cursor: impl FnOnce() -> Option<(u16, u16)>,
    ) -> Result<Option<Paint>, TuiError> {
        out.begin_tick();
        out.set_geometry(self.ui.terminal_size);
        if let Some(size) = self.ui.min_size.take() {
            out.invalidate_geometry(size);
        }
        let painting = out.writing_frame();
        if out.drain()? == WriteStatus::Accepted {
            return Ok(None);
        }
        if painting {
            self.acknowledge_pointer(out);
        }
        let mut cursor = Some(cursor);
        let mut probe = || cursor.take()?();
        if out.needs_rollback() && out.clear_resized_dock(&mut probe)? == WriteStatus::Accepted {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        self.finish_publication(out);
        if let Some(resume) = &mut self.ui.program_resume
            && resume.flush(out)? == WriteStatus::Accepted
        {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        if let Some(text) = self.session.copy.take().or_else(|| {
            self.session
                .log
                .as_mut()
                .and_then(history::log::Log::take_copy)
        }) && out.request_clipboard(&text)? == WriteStatus::Accepted
        {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        self.acknowledge_selection(out);
        self.expire_quit(now);
        if self.session.activity.update(now, self.phase()) {
            self.session.scheduler.immediate();
        }
        if self.search_ready() {
            self.session.scheduler.immediate();
        }
        let Some(paint) = self.session.scheduler.take(now) else {
            return Ok(None);
        };
        self.update_live(paint);
        if self.surface() == Surface::Viewer {
            self.update_search();
        }
        let mut layout = self.dock_layout();
        // A drained transition is not a presented frame. Resume any blocked
        // step next tick and acknowledge only the paint that closes the update.
        let surface = if self.inline() {
            let rows = self.ui.size.1 - layout.live.start;
            match out.enter_inline(rows)? {
                WriteStatus::Drained => out.clear_resized_dock(probe)?,
                status => status,
            }
        } else {
            out.enter_alt(probe)?
        };
        if surface == WriteStatus::Accepted {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        if self.inline() && self.refresh_inline(out) {
            layout = self.dock_layout();
            out.enter_inline(self.ui.size.1 - layout.live.start)?;
        }
        // Only the chosen preview may request artifacts, never an input or reflow probe.
        for request in layout.preview.requests.drain(..) {
            self.session.viewport.artifacts.request(request);
        }
        if !self.publish(out, layout.preview.hold)? {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        let frame = out.frame(self.ui.size.0, self.ui.size.1);
        let mut frame = self.frame_into(&layout, frame);
        if self.session.stalled_paste && self.surface() != Surface::Draft {
            frame.put_str(0, 0, Self::PASTE_HINT, crate::view::style::WARN);
        }
        self.stage_pointer(layout.live);
        let status = out.paint(frame)?;
        if status == WriteStatus::Drained {
            self.acknowledge_pointer(out);
        }
        self.acknowledge_selection(out);
        if status == WriteStatus::Drained && out.shadow().is_none() {
            self.session.scheduler.immediate();
            return Ok(None);
        }
        Ok(Some(paint))
    }

    fn committed(&mut self, rec: &Record, replaying: bool, host: &impl TuiHost) {
        if rec.seq <= self.session.transcript.rev() {
            return;
        }
        let n = self.session.transcript.items().len();
        let cwd = self
            .session
            .snapshot
            .settings
            .as_ref()
            .map(|s| s.cwd.as_path());
        if !self.session.transcript.apply_in(rec, cwd) {
            return;
        }
        self.session
            .viewport
            .observe_batch(&self.session.transcript);
        if matches!(
            rec.entry,
            Entry::AssistantCommitted { .. }
                | Entry::AgentInterrupted { .. }
                | Entry::TurnEnded { .. }
                | Entry::TurnStarted { .. }
                | Entry::OperatorStarted { .. }
                | Entry::TurnResumed { .. }
        ) {
            self.session.viewport.commit_live(
                self.session
                    .transcript
                    .items()
                    .get(n)
                    .or_else(|| self.session.transcript.items().last()),
                &self.session.live_rows,
            );
            self.clear_live();
        }
        let committed_occ = match &rec.entry {
            Entry::ToolResult { occ, .. } => Some(*occ),
            Entry::AgentProgress {
                update:
                    ion_session::AgentUpdate::Tool {
                        occ: Some(occ),
                        status: Some(_),
                        ..
                    },
                ..
            } => Some(*occ),
            _ => None,
        };
        if let Some(occ) = committed_occ {
            // This revision can also flush accepted steers. Only its primary
            // item replaces the live occurrence, even before the next frame.
            if let Some(result) = self.session.transcript.items().get(n) {
                self.session
                    .viewport
                    .commit_tool(occ, result.id, &self.session.live_rows);
            }
            self.session.live_dirty = true;
        }
        self.session.usage.record(&rec.entry, host);
        match &rec.entry {
            Entry::OperatorStarted { turn, .. }
                if !replaying && self.session.active == Some(*turn) =>
            {
                self.session.operator = true;
            }
            Entry::Compaction { .. } if !replaying => {
                if let Some(s) = &mut self.session.snapshot.settings {
                    s.context_tokens = None;
                }
            }
            Entry::TurnStopRequested { turn, .. } | Entry::TurnJoining { turn, .. }
                if !replaying =>
            {
                self.observe_stop(*turn);
            }
            _ => {}
        }
        // The terminal remembers accepted input before expansion. Journal
        // replay can seed older history, but must not duplicate live admissions
        // or turn a skill or template invocation into a stale copy of its body.
        if self.session.recall.is_some()
            || self.session.recall_through.is_some_and(|end| rec.seq > end)
        {
            self.session.scheduler.immediate();
            return;
        }
        match &rec.entry {
            Entry::TurnStarted {
                input: msg,
                origin: ion_session::PromptOrigin::User(_),
                ..
            }
            | Entry::SteerAdmitted { input: msg, .. } => {
                if replaying {
                    self.ui.composer.replay_input(msg.text(), true);
                } else {
                    self.remember_input(msg.text(), true);
                }
            }
            Entry::OperatorStarted { call, .. } => {
                // SDK operators need not be shell calls. Only recall a lossless shell draft.
                if let Some(ItemKind::Operator(text)) = self
                    .session
                    .transcript
                    .items()
                    .get(n)
                    .map(|item| &item.kind)
                    && let Some((command, include)) = shell::parse(text)
                    && host.shell_call(command, include).as_ref() == Some(call)
                {
                    if replaying {
                        self.ui.composer.replay_input(text.clone(), false);
                    } else {
                        self.remember_input(text.clone(), false);
                    }
                }
            }
            _ => {}
        }
        self.session.scheduler.immediate();
    }

    fn set_compacting(&mut self, active: bool) {
        if self.session.compacting != active {
            self.session.compacting = active;
            self.disarm();
            self.session.scheduler.immediate();
        }
    }
}
