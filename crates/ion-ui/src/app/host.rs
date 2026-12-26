use std::{path::PathBuf, sync::Arc};

use ion_agent::{ModelProvider, RuntimeError, Session, StreamFuture, ToolUpdate};
use ion_ai::{Effort, ModelId, ModelRef, ProviderId, Request, WireError};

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
    Mixed,
    Unrouted,
    Error(String),
}

#[derive(Default, Clone)]
pub struct ModelFacts {
    /// Discovery found the ID but cannot determine which connection to use.
    pub connection_conflict: bool,
    pub controls: Option<ModelMeta>,
    pub priority: bool,
    pub context: Option<u64>,
    pub released: Option<String>,
}

/// Search includes offline identities; browsing and cycling only use rows.
#[derive(Default)]
pub struct ModelCatalog {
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTarget {
    /// Use the same canonical parent as `SessionClient::history_path` for an open journal.
    pub path: PathBuf,
    pub id: ion_session::SessionId,
    pub rev: ion_session::Seq,
    pub named: bool,
    /// Workspace recorded at the listed revision, even in an all-folders listing.
    pub workspace: Option<String>,
}

impl SessionTarget {
    pub(super) fn is_current(&self, session: &ion_agent::SessionClient) -> bool {
        session.id() == &self.id && session.history_path() == Some(self.path.as_path())
    }

    pub(super) fn creation_key(&self) -> Option<&str> {
        // Ion IDs are UUIDv7, including the UUID after a fork prefix. Keep
        // untimed host IDs in activity order rather than guessing from mtime.
        let id = self.id.0.strip_prefix("fork-").unwrap_or(&self.id.0);
        (id.len() == 36 && id.as_bytes()[14] == b'7').then_some(id)
    }
}

type Retirement = std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// A successful open transfers the new session and any resources that
/// must outlive the previous session's workers.
#[must_use]
pub struct SessionSwitch {
    pub session: Session,
    pub retire: Option<Retirement>,
}

impl From<Session> for SessionSwitch {
    fn from(session: Session) -> Self {
        Self {
            session,
            retire: None,
        }
    }
}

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
    Pin,
    Unpin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelOptions {
    pub effort: Option<Effort>,
    pub save: ModelSave,
    /// None uses the model's saved speed.
    pub fast: Option<bool>,
}

pub struct ModelSwitch {
    pub meta: ModelMeta,
    /// A save failure does not undo a switch already accepted by the session.
    pub saved: Result<(), String>,
    pub retired: Result<(), String>,
}

impl ModelSwitch {
    /// The switch already took effect. Surface persistence and cleanup
    /// failures without implying the old model is still selected.
    pub fn check_saved(self, id: &str, save: bool) -> Result<(), String> {
        let errors = [
            self.saved.err().map(|err| {
                if save {
                    format!("could not save model preferences: {err}")
                } else {
                    format!("could not save the route for resume: {err}")
                }
            }),
            self.retired
                .err()
                .map(|err| format!("could not retire old tools: {err}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("Switched to {id}, but {}", errors.join("; ")))
        }
    }

    pub async fn apply(
        session: &Session,
        (client, model): ModelRoute,
        meta: ModelMeta,
        effort: Option<Effort>,
        tools: Option<ToolUpdate>,
    ) -> Result<Self, String> {
        if let Some(level) = effort
            && !meta.levels().any(|e| e == Some(level))
        {
            return Err(format!(
                "Thinking level {} is unsupported by this model",
                level.label()
            ));
        }
        session
            .set_model(
                client,
                model,
                meta.context_window,
                effort.or(meta.effective_default()),
                tools,
            )
            .await
            .map_err(notice)?;
        Ok(Self {
            meta,
            saved: Ok(()),
            retired: Ok(()),
        })
    }
}

pub type ModelRoute = (Arc<dyn ModelProvider>, ModelRef);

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
    pub efforts: Option<&'static [Effort]>,
    pub requires_thinking: bool,
    pub fast: bool,
}

impl ModelMeta {
    pub(super) fn effective_default(self) -> Option<Effort> {
        self.default_effort
            .filter(|saved| self.levels().any(|level| level == Some(*saved)))
    }

    pub(super) fn marks_default(self, level: Option<Effort>) -> bool {
        self.default_effort.is_some() && self.effective_default() == level
    }

    pub(super) fn thinking_choices(self) -> impl Iterator<Item = Option<Effort>> + Clone {
        std::iter::once(None).chain(self.levels())
    }

    pub(super) fn levels(self) -> impl Iterator<Item = Option<Effort>> + Clone {
        let enabled = self.efforts.unwrap_or(Effort::STANDARD).iter().copied();
        (!self.requires_thinking)
            .then_some(Effort::Off)
            .into_iter()
            .chain(enabled)
            .map(Some)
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
    pub subagents: bool,
    pub code_exec: bool,
    pub web_search: bool,
    pub web_fetch: bool,
    pub file_search: bool,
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
            subagents: false,
            code_exec: false,
            web_search: false,
            web_fetch: false,
            file_search: false,
        }
    }
}

// Runtime profiles require a nonempty provider ID; this one cannot name a saved route.
pub const UNCONFIGURED_PROVIDER: &str = "@unconfigured";

struct UnconfiguredProvider;

impl ModelProvider for UnconfiguredProvider {
    fn available(&self) -> bool {
        false
    }

    fn stream(&self, _req: Request) -> StreamFuture<'_> {
        Box::pin(std::future::ready(Err(WireError::Auth(
            "No model configured; run /providers".into(),
        ))))
    }
}

pub fn unavailable_route(model: Option<ModelRef>) -> ModelRoute {
    (
        Arc::new(UnconfiguredProvider),
        model.unwrap_or_else(|| ModelRef {
            provider: ProviderId(UNCONFIGURED_PROVIDER.into()),
            model: ModelId("no model".into()),
        }),
    )
}

pub(super) fn is_unconfigured(model: &ModelRef) -> bool {
    model.provider.0.is_empty() || model.provider.0 == UNCONFIGURED_PROVIDER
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
pub trait TuiHost {
    /// Explicit quit, before the final redraw. Embedded views detach by default.
    /// A host that owns execution can request shutdown here and join on return.
    fn on_quit(&self, _session: &Session) {}

    /// Opt into workspace-scoped editor recall for saved sessions.
    fn input_history_dir(&self) -> Option<PathBuf> {
        None
    }

    /// Return cwd-relative paths without a leading "./", with trailing "/" for directories. A nonempty query
    /// scopes discovery to its directory and filters by the leaf. Offload blocking I/O:
    /// the terminal polls this future alongside input and drops it on session switch.
    async fn discover_files(&self, _cwd: PathBuf, _query: String) -> Vec<String> {
        Vec::new()
    }

    /// Like file discovery, this is polled alongside input and may be dropped.
    async fn discover_skills(&self, _cwd: PathBuf) -> Result<Vec<SkillCommand>, String> {
        Ok(Vec::new())
    }

    /// Offload blocking reads. The terminal drops this future when the draft changes.
    async fn expand_skill(&self, _skill: SkillCommand, _args: String) -> Result<String, String> {
        Err("Skill commands are unavailable".into())
    }

    fn models(&self) -> Result<ModelCatalog, String> {
        Ok(ModelCatalog::default())
    }

    fn execution_summary(&self) -> Option<&str> {
        None
    }

    fn saved_models(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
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

    fn shell_call(
        &self,
        _command: &str,
        _include_in_context: bool,
    ) -> Option<ion_session::OperatorCall> {
        None
    }

    fn read_only(&self) -> bool {
        false
    }

    fn model_meta(&self, _model: &ModelRef) -> ModelMeta {
        ModelMeta::default()
    }

    fn default_model(&self) -> Option<String> {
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
        Err("No model routes available".into())
    }

    async fn switch_model(
        &self,
        session: &Session,
        id: &str,
        options: ModelOptions,
    ) -> Result<ModelSwitch, String> {
        let ModelOptions { effort, save, fast } = options;
        if fast == Some(true) {
            return Err("Fast mode is unavailable".into());
        }
        if matches!(save, ModelSave::Pin | ModelSave::Unpin) {
            return Err("Saving model defaults is unavailable".into());
        }
        let route = self.model(id).await?;
        let meta = self.model_meta(&route.1);
        ModelSwitch::apply(session, route, meta, effort, None).await
    }

    async fn save_model_effort(
        &self,
        _session: &Session,
        _model: &ModelRef,
        _effort: Option<Effort>,
    ) -> Result<(), String> {
        Err("Saving model defaults is unavailable".into())
    }

    /// Offload blocking I/O. The terminal polls this alongside input and drops
    /// the future when the picker closes. `None` searches all folders.
    async fn sessions(&self, _cwd: Option<PathBuf>) -> Result<SessionRows, String> {
        Ok(Box::new(std::iter::empty()))
    }

    async fn workspace_notice(&self, _session: &Session) -> Result<Option<String>, String> {
        Ok(None)
    }

    async fn open(
        &self,
        _current: &Session,
        _target: Option<&SessionTarget>,
    ) -> Result<SessionSwitch, String> {
        Err("Session switching is unavailable".into())
    }

    /// Create a forked session containing the settled prefix before the
    /// target user message, and open it.
    async fn fork(
        &self,
        _current: &Session,
        _target: &ForkTarget,
    ) -> Result<SessionSwitch, String> {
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
    async fn tree(
        &self,
        _current: &Session,
        _target: &TreeTarget,
    ) -> Result<SessionSwitch, String> {
        Err("Session tree is unavailable".into())
    }

    /// Duplicate the current session at its current (settled) head.
    async fn clone_session(&self, _current: &Session) -> Result<SessionSwitch, String> {
        Err("Cloning is unavailable".into())
    }
}

impl TuiHost for () {}

pub(super) fn notice(err: RuntimeError) -> String {
    match err {
        RuntimeError::Compacting => "Compaction already running".into(),
        RuntimeError::Machine(ion_session::MachineError::TurnActive(_)) => {
            "A turn is active. Press Esc to stop it first.".into()
        }
        RuntimeError::PassiveTurn(_) => "A turn is paused. Type /recover to recover it.".into(),
        _ => err.to_string(),
    }
}
