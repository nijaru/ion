use std::path::PathBuf;

use ion_agent::{RuntimeError, Session, ToolUpdate};
use ion_ai::{Effort, ModelRef};
use ion_harness::{SessionTarget, routes::ModelRoute};

use crate::PickerRow;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub access: ProviderAccess,
    pub saved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderAccess {
    Subscription { status: String, usable: bool },
    Key { env: Option<String>, present: bool },
    NoKey,
    Agent,
    Mixed,
    Unrouted,
    Error(String),
}

#[derive(Default, Clone)]
pub struct ModelFacts {
    /// Launch policy that prevents using this route.
    pub restriction: Option<&'static str>,
    /// Discovery found the ID but cannot determine which connection to use.
    pub connection_conflict: bool,
    pub controls: Option<ModelMeta>,
    /// Enter selects directly when controls are inferred rather than advertised.
    pub quick_select: bool,
    pub context: Option<u64>,
    pub released: Option<String>,
}

/// Search includes offline identities; browsing and cycling only use rows.
#[derive(Default)]
pub struct ModelCatalog {
    /// Each agent provider owns its own model cycle. Other routes share Ion's.
    pub agents: std::collections::BTreeSet<String>,
    /// Snapshot of each ACP provider's launch/bridge identity at catalog load.
    pub agent_owners: std::collections::BTreeMap<String, String>,
    /// Selection and default from the same configuration snapshot as the rows.
    pub saved: Vec<String>,
    pub default_model: Option<String>,
    pub rows: Vec<PickerRow<String>>,
    pub offline: Vec<PickerRow<String>>,
    pub facts: std::collections::BTreeMap<String, ModelFacts>,
}

impl From<Vec<PickerRow<String>>> for ModelCatalog {
    fn from(rows: Vec<PickerRow<String>>) -> Self {
        Self {
            rows,
            ..Self::default()
        }
    }
}

/// A user message to fork from: its journal seq and verbatim text (the
/// text becomes the draft in the forked session).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForkTarget {
    pub seq: ion_session::Seq,
    pub text: String,
}

/// One settled point in a session lineage: a journal and the rev it is
/// settled through, identified by the rolling prefix signature at that
/// rev. `text` restores the selected immediate user prompt, if any.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeTarget {
    pub journal: PathBuf,
    pub session: ion_session::SessionId,
    pub through: ion_session::Seq,
    pub sig: [u8; 32],
    pub text: String,
}

pub use ion_session::sqlite::HistoryBinding as TreeSource;

pub(super) mod task;
pub use task::Task;

pub struct Reload {
    pub meta: ModelMeta,
    /// Failure to retire old resources does not undo an accepted profile.
    pub retired: Result<(), String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelSave {
    #[default]
    Temporary,
    Remember,
}

/// A live session already chose its effort, including leaving it to the provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EffortChoice {
    #[default]
    Saved,
    Exact(Option<Effort>),
}

impl EffortChoice {
    pub fn from_override(level: Option<Effort>) -> Self {
        level.map_or(Self::Saved, |level| Self::Exact(Some(level)))
    }

    /// Only the dedicated remove-default action erases a saved preference.
    pub fn remembered(self, saved: Option<Effort>) -> Option<Effort> {
        match self {
            Self::Exact(Some(level)) => Some(level),
            _ => saved,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelOptions {
    pub effort: EffortChoice,
    pub save: ModelSave,
    /// None uses the model's saved speed.
    pub fast: Option<bool>,
    /// Optional execution owner (`None` for native, `Some(peer_id)` for ACP)
    /// already validated by the UI so the host rejects a disk change before switch.
    pub expected_owner: Option<Option<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    pub id: String,
    pub owner: Option<String>,
    pub options: ModelOptions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentChange {
    EnableAntigravity,
    Refresh,
    Disable,
}

pub struct ModelSwitch {
    pub meta: ModelMeta,
    /// Failures after the session accepted the switch do not undo it.
    pub warnings: Vec<String>,
}

impl ModelSwitch {
    pub fn check(self, id: &str) -> Result<(), String> {
        if self.warnings.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Switched to {id}, but {}",
                self.warnings.join("; ")
            ))
        }
    }

    /// Install a prepared selection without reapplying model defaults.
    pub async fn apply_resolved(
        session: &Session,
        (backend, model): (ion_agent::ExecutionBackend, ModelRef),
        meta: ModelMeta,
        effort: Option<Effort>,
        tools: Option<ToolUpdate>,
    ) -> Result<Self, String> {
        session
            .set_backend(backend, model, meta.context_window, effort, tools)
            .await
            .map_err(notice)?;
        Ok(Self {
            meta,
            warnings: Vec::new(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelMeta {
    pub context_window: Option<u64>,
    pub pricing: Option<ModelPricing>,
    /// Saved preference, including values no longer offered by this model.
    pub default_effort: Option<Effort>,
    pub efforts: Option<ion_ai::EffortSet>,
    /// None if this model has no speed tiers.
    pub default_fast: Option<bool>,
    pub fast: bool,
}

impl ModelMeta {
    pub fn resolve_effort(
        self,
        backend: &ion_agent::ExecutionBackend,
        choice: EffortChoice,
    ) -> Result<Option<Effort>, String> {
        let EffortChoice::Exact(effort) = choice else {
            return Ok(self.effective_default());
        };
        // ACP choices are suggestions until the peer selects the model and
        // returns its current options. Don't reject an explicit level on cache data.
        if matches!(backend, ion_agent::ExecutionBackend::Agent(_)) {
            return Ok(effort);
        }
        ion_harness::routes::check_effort(self.supported_levels(), effort)
            .map_err(|err| err.to_string())?;
        Ok(effort)
    }

    pub fn effective_default(self) -> Option<Effort> {
        self.default_effort
            .filter(|saved| self.supported_levels().contains(*saved))
    }

    pub(super) fn marks_default(self, level: Option<Effort>) -> bool {
        self.default_effort.is_some() && self.effective_default() == level
    }

    pub(super) fn configurable_thinking(self) -> bool {
        self.levels().any(|level| level != Some(Effort::Off))
    }

    pub(super) fn thinking_choices(self) -> impl Iterator<Item = Option<Effort>> + Clone {
        std::iter::once(None).chain(self.levels())
    }

    fn supported_levels(self) -> ion_ai::EffortSet {
        self.efforts.unwrap_or_else(|| {
            std::iter::once(Effort::Off)
                .chain(Effort::STANDARD.iter().copied())
                .collect()
        })
    }

    pub(super) fn levels(self) -> impl Iterator<Item = Option<Effort>> + Clone {
        self.supported_levels().levels().map(Some)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatusOptions {
    pub show_tokens: bool,
    pub show_cache_hit: bool,
    pub show_ttft: bool,
    pub show_tps: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolSetting {
    Subagents,
    CodeExec,
    WebSearch,
    WebFetch,
    FileSearch,
}

impl ToolSetting {
    pub fn names(self) -> &'static [&'static str] {
        match self {
            Self::Subagents => &["subagent"],
            Self::CodeExec => &["codemode"],
            Self::WebSearch => &["web_search"],
            Self::WebFetch => &["web_fetch"],
            Self::FileSearch => ion_harness::FILE_SEARCH,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Subagents => "Subagents",
            Self::CodeExec => "Code Mode",
            Self::WebSearch => "Web search",
            Self::WebFetch => "Web fetch",
            Self::FileSearch => "File search tools",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UiPrefs {
    pub group_tools: bool,
    pub inline_diffs: bool,
    pub show_tokens: bool,
    pub show_cache_hit: bool,
    pub show_ttft: bool,
    pub show_tps: bool,
    pub show_thinking: bool,
    pub auto_compact: bool,
    pub default_fullscreen: bool,
    pub compaction_hints: bool,
    pub hints_override: Option<bool>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self::from_settings(Default::default(), &Default::default())
    }
}

impl UiPrefs {
    pub fn from_settings(
        ui: ion_harness::config::UiSettings,
        compaction: &ion_harness::config::CompactionSettings,
    ) -> Self {
        Self {
            group_tools: ui.group_tools,
            inline_diffs: ui.inline_diffs,
            show_tokens: ui.show_tokens,
            show_cache_hit: ui.show_cache_hit,
            show_ttft: ui.show_ttft,
            show_tps: ui.show_tps,
            show_thinking: ui.show_thinking,
            auto_compact: compaction.enabled,
            default_fullscreen: ui.fullscreen,
            compaction_hints: compaction.hints,
            hints_override: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SkillCommand {
    pub name: String,
    pub path: PathBuf,
}

/// Newest first. Iterating may read previews; the terminal pulls pages off the input thread.
pub type SessionRows = Box<dyn ExactSizeIterator<Item = PickerRow<SessionTarget>> + Send>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialChange {
    Login,
    Logout,
}

#[allow(async_fn_in_trait)]
pub trait TuiHost: Sized {
    /// Called after joining this host's session, even if joining failed.
    async fn close_resources(self) -> Result<(), String> {
        Ok(())
    }

    /// Questions and one-shot approvals for the interactive session.
    fn inbox(&self) -> Option<&ion_agent::DecisionInbox> {
        None
    }

    /// Explicit quit, before the final redraw. Embedded views detach by default.
    /// A host that owns execution can request shutdown here and join on return.
    fn on_quit(&self, _session: &Session) {}

    /// Return only a safe, repeatable command for this attachment. None
    /// withdraws the previous session's program resume record.
    async fn program_resume(
        &self,
        _session: &Session,
        _cwd: &std::path::Path,
    ) -> Option<ion_tui::screen::ResumeCommand> {
        None
    }

    /// Opt into workspace-scoped editor recall for saved sessions.
    fn input_history_dir(&self) -> Option<PathBuf> {
        None
    }

    /// Return cwd-relative paths without a leading "./", with trailing "/" for directories. A nonempty query
    /// scopes discovery to its directory and filters by the leaf. Offload blocking I/O:
    /// the terminal polls this future alongside input and drops it on session switch.
    async fn discover_files(&self, _cwd: PathBuf, _query: String) -> ion_harness::FileMatches {
        ion_harness::FileMatches::default()
    }

    /// Take one snapshot for completion, the picker and submission on attach and reload.
    async fn prompt_templates(&self, _cwd: PathBuf) -> ion_harness::templates::Discovery {
        Default::default()
    }

    /// Like file discovery, this is polled alongside input and may be dropped.
    async fn discover_skills(&self, _cwd: PathBuf) -> Result<Vec<SkillCommand>, String> {
        Ok(Vec::new())
    }

    /// Offload blocking reads. The terminal drops this future when the draft changes.
    async fn expand_skill(&self, _skill: SkillCommand, _args: String) -> Result<String, String> {
        Err("Skill commands are unavailable".into())
    }

    /// Load saved and cached models without probing providers. Offload blocking
    /// reads: a picker or argument completion may drop this future at any time.
    async fn models(&self) -> Result<ModelCatalog, String> {
        Ok(ModelCatalog::default())
    }

    fn execution_summary(&self) -> Option<&str> {
        None
    }

    fn cli_models(&self) -> &[String] {
        &[]
    }

    fn save_models(&self, _before: &[String], _models: &[String]) -> Result<(), String> {
        Err("Saving model scope is unavailable".into())
    }

    /// Return cycling order, including unavailable rows for unresolved patterns.
    fn cycle_order(
        &self,
        rows: Vec<PickerRow<String>>,
        patterns: &[String],
    ) -> Vec<PickerRow<String>> {
        if patterns.is_empty() {
            return rows;
        }
        patterns
            .iter()
            .filter_map(|id| rows.iter().find(|r| r.id == *id).cloned())
            .collect()
    }

    /// Refresh the snapshot returned by `models`. Dropped when the picker closes.
    async fn discover_models(&self, _provider: Option<String>) -> Result<(), String> {
        Ok(())
    }

    fn antigravity_available(&self) -> bool {
        false
    }

    async fn configure_agent(&self, _id: &str, _change: AgentChange) -> Result<(), String> {
        Err("Agent configuration unavailable".into())
    }

    fn agent_model(&self, _id: &str) -> Result<String, String> {
        Err("Agent unavailable".into())
    }

    /// Identity of the trusted execution backend, not a display name.
    fn model_owner(&self, _id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    async fn handoff(
        &self,
        _current: &Session,
        _target: &Destination,
        _excerpt: Option<String>,
    ) -> Result<Task<Self>, String> {
        Err("Handoff unavailable".into())
    }

    fn providers(&self) -> Result<Vec<ProviderInfo>, String> {
        Ok(Vec::new())
    }

    async fn add_provider(&self) -> Result<String, String> {
        Err("Custom providers are unavailable".into())
    }

    fn login_providers(&self) -> Vec<PickerRow<String>> {
        Vec::new()
    }

    fn logout_providers(&self) -> Vec<PickerRow<String>> {
        Vec::new()
    }

    async fn login(&self, _provider: &str) -> Result<String, String> {
        Err("Login is unavailable".into())
    }

    async fn logout(&self, _provider: &str) -> Result<String, String> {
        Err("Logout is unavailable".into())
    }

    async fn reload(&self, _session: &Session) -> Result<Reload, String> {
        Err("Resource reload is unavailable".into())
    }

    fn ui_prefs(&self) -> UiPrefs {
        UiPrefs::default()
    }

    fn auto_compact_locked(&self) -> bool {
        false
    }

    fn search_settings(&self) -> Option<ion_harness::SearchStatus> {
        None
    }

    async fn set_search(
        &self,
        _session: &Session,
        _settings: ion_harness::config::SearchSettings,
    ) -> Result<(), String> {
        Err("Search settings are unavailable".into())
    }

    fn tool_locked(&self, _tool: ToolSetting) -> bool {
        true
    }

    async fn set_tool(
        &self,
        _session: &Session,
        _tool: ToolSetting,
        _enabled: bool,
    ) -> Result<(), String> {
        Err("Tool configuration is unavailable".into())
    }

    /// Persist only changes from this input batch, not stale values from
    /// other sessions that share the same preferences file.
    fn save_ui_prefs(&self, _before: UiPrefs, _prefs: UiPrefs) -> Result<(), String> {
        Ok(())
    }

    /// A control never falls back to running the text as a new command.
    fn job_call(&self, _id: uuid::Uuid, _input: Option<&str>) -> Option<ion_session::OperatorCall> {
        None
    }

    fn shell_call(
        &self,
        _command: &str,
        _include_in_context: bool,
    ) -> Option<ion_session::OperatorCall> {
        None
    }

    /// Effective launch authority, when the host uses Ion's coding tools.
    fn execution_access(&self) -> Option<ion_harness::Access> {
        None
    }

    fn model_meta(&self, _model: &ModelRef) -> ModelMeta {
        ModelMeta::default()
    }

    /// A connected agent can revise its controls while answering a prompt.
    fn live_model_meta(&self, _model: &ModelRef) -> Option<ModelMeta> {
        None
    }

    /// Called after the prompt has closed and the terminal is restored.
    /// Rebind affected routes here before the next submission.
    async fn credentials_changed(
        &self,
        _session: &Session,
        _provider: &str,
        _change: CredentialChange,
        message: String,
    ) -> Result<String, RuntimeError> {
        Ok(message)
    }

    async fn model(&self, _id: &str) -> Result<ModelRoute, String> {
        Err("No models available".into())
    }

    async fn switch_model(
        &self,
        session: &Session,
        id: &str,
        options: ModelOptions,
    ) -> Result<ModelSwitch, String> {
        let ModelOptions { effort, fast, .. } = options;
        if fast == Some(true) {
            return Err("Fast mode is unavailable".into());
        }
        let route = self.model(id).await?;
        let meta = self.model_meta(&route.1);
        let backend = ion_agent::ExecutionBackend::Model(route.0);
        let effort = meta.resolve_effort(&backend, effort)?;
        ModelSwitch::apply_resolved(session, (backend, route.1), meta, effort, None).await
    }

    /// Toggle the startup pin against the displayed config, without switching sessions.
    fn save_default_model(&self, _id: &str, _before: Option<&str>) -> Result<(), String> {
        Err("Saving model defaults is unavailable".into())
    }

    async fn save_model_speed(
        &self,
        _session: &Session,
        _model: &ModelRef,
        _fast: bool,
    ) -> Result<(), String> {
        Err("Saving speed defaults is unavailable".into())
    }

    async fn save_model_effort(
        &self,
        _session: &Session,
        _model: &ModelRef,
        _effort: Option<Effort>,
    ) -> Result<(), String> {
        Err("Saving model defaults is unavailable".into())
    }

    /// Launch policy, independent of whether the current session has a journal.
    /// The picker checks this up front; the host must still guard listing and opening.
    fn require_saved_sessions(&self) -> Result<(), String> {
        Ok(())
    }

    /// Offload blocking I/O. The terminal polls this alongside input and drops
    /// the future when the picker closes. `None` searches all folders.
    async fn sessions(&self, _cwd: Option<PathBuf>) -> Result<SessionRows, String> {
        Ok(Box::new(std::iter::empty()))
    }

    /// Whether a saved journal can be reached again through this host's picker.
    async fn lists_journal(&self, _binding: ion_session::sqlite::HistoryBinding) -> bool {
        true
    }

    async fn workspace_notice(&self, _session: &Session) -> Result<Option<String>, String> {
        Ok(None)
    }

    async fn open(
        &self,
        _current: &Session,
        _target: Option<&SessionTarget>,
    ) -> Result<Task<Self>, String> {
        Err("Session switching is unavailable".into())
    }

    /// Create a forked session containing the settled prefix before the
    /// target user message, and open it.
    async fn fork(&self, _current: &Session, _target: &ForkTarget) -> Result<Task<Self>, String> {
        Err("Forking is unavailable".into())
    }

    /// Branch points in the current session's lineage, newest first.
    async fn tree_points(
        &self,
        _current: &TreeSource,
    ) -> Result<Vec<PickerRow<TreeTarget>>, String> {
        Err("Session tree is unavailable".into())
    }

    /// Open the branch ending at the target point, forking it first if no
    /// existing journal ends there.
    async fn tree(&self, _current: &Session, _target: &TreeTarget) -> Result<Task<Self>, String> {
        Err("Session tree is unavailable".into())
    }

    /// Duplicate the current session at its current (settled) head.
    async fn clone_session(&self, _current: &Session) -> Result<Task<Self>, String> {
        Err("Cloning is unavailable".into())
    }
}

impl TuiHost for () {}

pub(super) const TURN_ACTIVE: &str = "A turn is active. Press Esc to stop it first.";
pub(super) const TURN_PAUSED: &str = "A turn is paused. Type /recover to recover it.";

pub(super) fn notice(err: RuntimeError) -> String {
    match err {
        RuntimeError::Compacting => "Compaction already running".into(),
        RuntimeError::Machine(ion_session::MachineError::TurnActive(_)) => TURN_ACTIVE.into(),
        RuntimeError::PassiveTurn(_) => TURN_PAUSED.into(),
        _ => err.to_string(),
    }
}
