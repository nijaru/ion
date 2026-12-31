use std::{
    cell::{Cell, RefCell},
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ion_agent::Session;
use ion_ai::{Effort, ModelRef};
#[cfg(test)]
use ion_harness::routes::unavailable_route;
use ion_harness::{SessionTarget, routes::ModelMeta};
use ion_harness::{auth::CODEX_PROVIDER_ID, config::ConfigError};
use ion_tui::PickerRow;
use ion_ui::{
    ForkTarget, ModelCatalog, ProfileChange, SessionRows, SkillCommand, Task, TreeSource,
    TreeTarget, TuiHost, UiPrefs,
};

use crate::{
    args::{Cli, Tuning},
    auth,
};

use super::{Setup, ToolScope, discover};

mod agents;
mod credentials;
mod models;
mod providers;
mod resume;
mod routes;
mod sessions;
mod tools;
mod tree;

use ion_harness::prompt::WorkspaceResources;

pub struct Host<'a> {
    setup: &'a Setup,
    scope: RefCell<ToolScope>,
    cli: &'a Cli,
    tuning: RefCell<Tuning>,
    workspace: RefCell<WorkspaceResources>,
    prefs: Cell<UiPrefs>,
    discovered: Arc<Mutex<discover::Cache>>,
}

async fn verify_activation(
    session: &ion_agent::Session,
    active: Option<&std::sync::Arc<dyn ion_ai::ModelProvider>>,
    summary: Option<&std::sync::Arc<dyn ion_ai::ModelProvider>>,
) -> Result<(), ion_agent::RuntimeError> {
    if session.history_path().is_none() {
        return Ok(());
    }
    let recipient = |p: &std::sync::Arc<dyn ion_ai::ModelProvider>| {
        p.available()
            .then(|| ion_agent::ExecutionBackend::Model(p.clone()).destination())
    };
    let active = active.and_then(recipient);
    let summary = summary.and_then(recipient);
    if active.is_some() || summary.is_some() {
        let saved = session.reopen_state().await?;
        if saved.model.is_some()
            && !saved.destination.is_some_and(|d| {
                active.is_none_or(|id| id == d.primary)
                    && summary.is_none_or(|id| id == d.primary || Some(id) == d.summary)
            })
        {
            return Err(ion_agent::RuntimeError::InvalidConfig(
                "Saved destination changed or is unverified; choose /model explicitly".into(),
            ));
        }
    }
    Ok(())
}

fn prefs(cfg: &super::Config) -> UiPrefs {
    UiPrefs::from_settings(cfg.ui, &cfg.compaction)
}

impl<'a> Host<'a> {
    fn load_config(&self) -> Result<super::Config, ConfigError> {
        let cfg = self.setup.home.load()?;
        // A later validation failure must not expose a newly named key.
        self.scope.borrow().observe(&cfg, None);
        Ok(cfg)
    }

    fn shell_enabled(&self) -> bool {
        cfg!(unix)
            && matches!(
                self.execution_access(),
                Some(ion_harness::Access::FullAccess | ion_harness::Access::WorkspaceWrite)
            )
    }

    pub fn new(
        setup: &'a Setup,
        scope: ToolScope,
        cli: &'a Cli,
        workspace: WorkspaceResources,
    ) -> Self {
        let cfg = &setup.cfg;
        let prefs = prefs(cfg);
        Self {
            setup,
            scope: RefCell::new(scope),
            cli,
            tuning: RefCell::new(setup.opts.tuning.clone()),
            workspace: RefCell::new(workspace),
            prefs: Cell::new(prefs),
            discovered: Default::default(),
        }
    }
}

impl TuiHost for Host<'_> {
    fn inbox(&self) -> Option<&ion_agent::DecisionInbox> {
        self.setup.opts.inbox.as_ref()
    }

    async fn close_resources(self) -> Result<(), String> {
        if let Some(mcp) = self.scope.into_inner().current().mcp() {
            mcp.close().await.map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn on_quit(&self, session: &Session) {
        session.request_close(ion_agent::CloseMode::StopAndJoin);
    }

    async fn program_resume(
        &self,
        session: &Session,
        cwd: &std::path::Path,
    ) -> Option<ion_tui::screen::ResumeCommand> {
        self.resume_command(session, cwd).await
    }

    fn input_history_dir(&self) -> Option<PathBuf> {
        (!self.cli.no_session && self.scope.borrow().current().cfg.ui.input_history)
            .then(|| self.setup.home.path().join("input-history"))
    }

    async fn prompt_templates(&self, cwd: PathBuf) -> ion_harness::templates::Discovery {
        let home = self.setup.home.path().to_owned();
        tokio::task::spawn_blocking(move || ion_harness::templates::discover(&cwd, &home))
            .await
            .unwrap_or_else(|err| ion_harness::templates::Discovery {
                warning: Some(format!("Could not load prompt templates: {err}")),
                ..Default::default()
            })
    }

    async fn discover_skills(
        &self,
        _cwd: PathBuf,
    ) -> std::result::Result<Vec<SkillCommand>, String> {
        Ok(self
            .workspace
            .borrow()
            .skills
            .iter()
            .map(|s| SkillCommand {
                name: s.name.clone(),
                path: s.path.clone(),
            })
            .collect())
    }

    async fn expand_skill(
        &self,
        skill: SkillCommand,
        args: String,
    ) -> std::result::Result<String, String> {
        tokio::task::spawn_blocking(move || {
            ion_harness::skills::expand(&skill.path, &skill.name, &args)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    async fn discover_files(&self, cwd: PathBuf, query: String) -> ion_harness::FileMatches {
        let cancel = ion_agent::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || ion_harness::workspace_files(&cwd, &query, &cancel))
            .await
            .unwrap_or_default()
    }

    async fn models(&self) -> std::result::Result<ModelCatalog, String> {
        let setup = self.setup.clone();
        let cache = || {
            self.discovered
                .lock()
                .map_err(|_| "Model cache unavailable")
        };
        let mut snapshot = cache()?.clone();
        let mut env = self.scope.borrow().current().env.clone();
        let (catalog, snapshot) = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let cfg = setup.home.load().map_err(|err| err.to_string())?;
            // Like load_config, tighten exclusions even if the picker is dropped.
            env.deny(super::credential_names(&cfg, None));
            snapshot.restore(&setup.home, &cfg);
            Ok((setup.model_rows(cfg, &snapshot), snapshot))
        })
        .await
        .map_err(|err| err.to_string())??;
        cache()?.accept_restore(snapshot);
        Ok(catalog)
    }

    fn execution_summary(&self) -> Option<&str> {
        Some(
            self.execution_access()
                .map_or("No tools", ion_harness::Access::summary),
        )
    }

    fn cli_models(&self) -> &[String] {
        &self.cli.models
    }

    fn cycle_order(
        &self,
        rows: Vec<PickerRow<String>>,
        patterns: &[String],
    ) -> Vec<PickerRow<String>> {
        models::cycle_order(rows, patterns)
    }

    fn save_models(&self, before: &[String], models: &[String]) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                if cfg.enabled_models != before {
                    return Err(ConfigError::Route(
                        "enabled_models changed; reopen /selected-models".into(),
                    ));
                }
                cfg.enabled_models = models.to_vec();
                Ok(())
            })
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    async fn discover_models(&self, provider: Option<String>) -> std::result::Result<(), String> {
        discover::refresh(&self.setup.home, &self.discovered, provider).await
    }

    fn agent_options(
        &self,
    ) -> Result<std::collections::BTreeMap<String, ion_ui::AgentOption>, String> {
        // /agent needs no model metadata, credentials or discovery caches.
        self.load_config()
            .map_err(|e| e.to_string())?
            .acp
            .into_iter()
            .map(|p| {
                let option = ion_ui::AgentOption {
                    owner: super::peer::identity(&p).map_err(|e| e.to_string())?,
                    configuration: agents::configuration(&p),
                };
                Ok((p.id, option))
            })
            .collect()
    }

    fn antigravity_candidate(&self) -> Option<[u8; 32]> {
        ion_harness::config::AcpProvider::detect_antigravity()
            .as_ref()
            .map(agents::configuration)
    }

    async fn configure_agent(
        &self,
        id: &str,
        change: ion_ui::AgentChange,
        expected: [u8; 32],
    ) -> Result<(), String> {
        self.edit_agent(id, change, expected)
            .await
            .map_err(|err| err.to_string())
    }

    fn agent_model(&self, id: &str) -> Result<(String, ion_ui::ExpectedOwner), String> {
        let cfg = self.load_config().map_err(|err| err.to_string())?;
        let setup = super::startup::launch(
            &self.setup.home,
            &cfg,
            Some(id),
            None,
            None,
            super::startup::Mode::Terminal,
            &self.setup.opts,
        )
        .map_err(|e| e.to_string())?;
        let owner = match &setup.source {
            super::prepare::Source::Agent(peer) => ion_ui::ExpectedOwner::Peer(Some(
                super::peer::identity(peer).map_err(|e| e.to_string())?,
            )),
            super::prepare::Source::Native(_, Some(route)) => {
                ion_ui::ExpectedOwner::Connection(models::connection(route))
            }
            _ => ion_ui::ExpectedOwner::Native,
        };
        Ok((super::reopen::route_id(&setup.model), owner))
    }

    fn model_owner(&self, id: &str) -> Result<Option<String>, String> {
        let cfg = self.load_config().map_err(|err| err.to_string())?;
        let (p, _) = id.split_once('/').ok_or("Expected provider/model")?;
        let Some(peer) = super::peer::provider(&cfg, p) else {
            return Ok(None);
        };
        if let Some(reason) = self.setup.opts.peer_restriction(&peer) {
            return Err(reason.into());
        }
        super::peer::identity(&peer)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    async fn handoff(
        &self,
        current: &Session,
        target: &ion_ui::Destination,
        excerpt: Option<String>,
    ) -> Result<Task<Self>, String> {
        self.start_handoff(current, target, excerpt)
            .await
            .map_err(|e| e.to_string())
    }

    fn providers(&self) -> Result<Vec<ion_ui::ProviderInfo>, String> {
        let cfg = self.load_config().map_err(|err| err.to_string())?;
        providers::list(&self.setup.home, &cfg)
    }

    async fn add_provider(&self) -> Result<String, String> {
        if !io::stdin().is_terminal() {
            return Err("Provider setup requires terminal input; use ion use instead".into());
        }
        crate::auth::add_provider(&self.setup.home)
            .await
            .map_err(|err| err.to_string())
    }

    fn login_providers(&self) -> Vec<PickerRow<String>> {
        auth::login_providers(&self.setup.home)
    }

    fn logout_providers(&self) -> Vec<PickerRow<String>> {
        auth::logout_providers(&self.setup.home).unwrap_or_else(|err| {
            vec![PickerRow {
                id: String::new(),
                label: err.to_string(),
                available: false,
            }]
        })
    }

    async fn login(&self, provider: &str) -> std::result::Result<String, String> {
        if provider != CODEX_PROVIDER_ID && !io::stdin().is_terminal() {
            return Err("API key entry requires terminal input; use ion login instead".into());
        }
        auth::login_provider(&self.setup.home, provider, false, false)
            .await
            .map_err(|err| err.to_string())
    }

    async fn logout(&self, provider: &str) -> std::result::Result<String, String> {
        let msg = auth::logout_provider(&self.setup.home, provider)
            .await
            .map_err(|err| err.to_string())?;
        Ok(if self.load_config().is_err() {
            format!("Cannot load config.json; tools unchanged · {msg}")
        } else {
            msg
        })
    }

    async fn reload(&self, session: &Session) -> std::result::Result<ProfileChange, String> {
        self.reload_resources(session).await
    }

    fn ui_prefs(&self) -> UiPrefs {
        let t = &self.cli.tuning;
        let hints_override = if t.no_tools || t.no_compaction || t.no_compaction_hints {
            Some(false)
        } else {
            t.compaction_hints.then_some(true)
        };
        UiPrefs {
            hints_override,
            ..self.prefs.get()
        }
    }

    fn auto_compact_locked(&self) -> bool {
        self.cli.tuning.no_compaction
    }

    fn search_settings(&self) -> Option<ion_harness::SearchStatus> {
        let scope = self.scope.borrow();
        let current = scope.current();
        let defaults = current.cfg.default_tools.join(",");
        Some(
            current.web.status(
                self.setup
                    .opts
                    .tool_selection((!defaults.is_empty()).then_some(&defaults)),
            ),
        )
    }

    async fn set_search(
        &self,
        session: &Session,
        settings: ion_harness::config::SearchSettings,
    ) -> Result<(), String> {
        self.change_search(session, settings).await
    }

    fn tool_locked(&self, tool: ion_ui::ToolSetting) -> bool {
        let selection = self.setup.opts.tool_selection(None);
        tool.names().iter().any(|name| selection.locks(name))
    }

    async fn set_tool(
        &self,
        session: &Session,
        tool: ion_ui::ToolSetting,
        enabled: bool,
    ) -> Result<(), String> {
        self.change_tool(session, tool, enabled).await
    }

    fn save_ui_prefs(&self, before: UiPrefs, prefs: UiPrefs) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                let ui = &mut cfg.ui;
                if prefs.default_fullscreen != before.default_fullscreen {
                    ui.fullscreen = prefs.default_fullscreen;
                }
                if prefs.compaction_hints != before.compaction_hints
                    && self.ui_prefs().hints_override.is_none()
                {
                    cfg.compaction.hints = prefs.compaction_hints;
                }
                if prefs.group_tools != before.group_tools {
                    ui.group_tools = prefs.group_tools;
                }
                if prefs.inline_diffs != before.inline_diffs {
                    ui.inline_diffs = prefs.inline_diffs;
                }
                if prefs.show_tokens != before.show_tokens {
                    ui.show_tokens = prefs.show_tokens;
                }
                if prefs.show_cache_hit != before.show_cache_hit {
                    ui.show_cache_hit = prefs.show_cache_hit;
                }
                if prefs.show_ttft != before.show_ttft {
                    ui.show_ttft = prefs.show_ttft;
                }
                if prefs.show_tps != before.show_tps {
                    ui.show_tps = prefs.show_tps;
                }
                if prefs.show_thinking != before.show_thinking {
                    ui.show_thinking = prefs.show_thinking;
                }
                if prefs.auto_compact != before.auto_compact && !self.auto_compact_locked() {
                    cfg.compaction.enabled = prefs.auto_compact;
                }
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        self.prefs.set(prefs);
        Ok(())
    }

    fn job_call(&self, id: uuid::Uuid, input: Option<&str>) -> Option<ion_session::OperatorCall> {
        self.shell_enabled().then(|| ion_session::OperatorCall {
            tool: "bash".into(),
            args: serde_json::json!({"command_id": id, "stdin": input, "yield_ms": 250}),
            include_in_context: false,
        })
    }

    fn shell_call(
        &self,
        command: &str,
        include_in_context: bool,
    ) -> Option<ion_session::OperatorCall> {
        self.shell_enabled().then(|| ion_session::OperatorCall {
            tool: "bash".into(),
            args: serde_json::json!({"command": command}),
            include_in_context,
        })
    }

    fn execution_access(&self) -> Option<ion_harness::Access> {
        (!self.setup.opts.tuning.no_tools).then_some(self.setup.opts.access)
    }

    fn model_meta(&self, model: &ModelRef) -> ModelMeta {
        let scope = self.scope.borrow();
        let accepted = scope.current();
        if let Some(peer) = super::peer::provider(&accepted.cfg, &model.provider.0) {
            return self.peer_meta(&accepted.cfg, &peer, &super::reopen::route_id(model));
        }
        let route = accepted.route(&model.provider.0, &model.model.0, false);
        self.setup.opts.meta(&accepted.cfg, route.as_ref())
    }

    fn live_model_meta(&self, model: &ModelRef) -> Option<ModelMeta> {
        let scope = self.scope.borrow();
        let cfg = &scope.current().cfg;
        let peer = cfg.acp.iter().find(|p| p.id == model.provider.0)?;
        let catalog = self.setup.opts.live.get(peer)?;
        Some(super::peer::meta(
            cfg,
            &super::reopen::route_id(model),
            Some(&catalog),
        ))
    }

    async fn credentials_changed(
        &self,
        session: &Session,
        provider: &str,
        change: ion_ui::CredentialChange,
        message: String,
    ) -> Result<String, ion_agent::RuntimeError> {
        self.rebind(session, provider, change, message).await
    }

    async fn switch_model(
        &self,
        session: &Session,
        target: &ion_ui::Destination,
    ) -> std::result::Result<ProfileChange, String> {
        self.switch_route(session, target)
            .await
            .map(|(selected, _)| selected)
    }
    fn save_default_model(
        &self,
        id: &str,
        before: Option<&str>,
    ) -> std::result::Result<(), String> {
        self.pin_model(id, before)
    }
    async fn save_model_speed(
        &self,
        session: &Session,
        model: &ModelRef,
        fast: bool,
    ) -> std::result::Result<(), String> {
        self.save_preference(session, model, routes::Preference::Speed(fast))
            .await
    }
    async fn save_model_effort(
        &self,
        session: &Session,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        self.save_preference(session, model, routes::Preference::Thinking(effort))
            .await
    }
    fn require_saved_sessions(&self) -> std::result::Result<(), String> {
        if self.cli.no_session {
            return Err("/resume cannot be used with --no-session".into());
        }
        Ok(())
    }
    async fn sessions(&self, cwd: Option<PathBuf>) -> std::result::Result<SessionRows, String> {
        self.session_rows(cwd).await
    }
    async fn lists_journal(&self, binding: ion_session::sqlite::HistoryBinding) -> bool {
        let dir = self.setup.home.sessions();
        tokio::task::spawn_blocking(move || {
            super::Target::in_catalog(&dir, binding.path()).unwrap_or(false)
                // Startup --cwd can override a missing recorded workspace.
                // The picker must reopen with the recorded one.
                && super::reopen::visible_header(&binding).is_some_and(|header| {
                    header.workspace.is_none_or(|cwd| super::workspace(Some(cwd.into())).is_ok())
                })
        })
        .await
        .unwrap_or(false)
    }

    async fn workspace_notice(
        &self,
        session: &Session,
    ) -> std::result::Result<Option<String>, String> {
        let notice = Setup::workspace_notice(session)
            .await
            .map_err(|err| err.to_string())?;
        let workspace = self.workspace.borrow();
        let Some(first) = workspace.warnings.first() else {
            return Ok(notice);
        };
        let warning = format!(
            "Workspace warning: {}",
            crate::terminal_text::Filter::default().strip(first)
        );
        Ok(Some(match notice {
            Some(location) => format!("{location} · {warning}"),
            None => warning,
        }))
    }

    async fn open(
        &self,
        current: &Session,
        id: Option<&SessionTarget>,
    ) -> std::result::Result<Task<Self>, String> {
        self.open_at(current, id)
            .await
            .map_err(|err| err.to_string())
    }

    async fn fork(
        &self,
        current: &Session,
        target: &ForkTarget,
    ) -> std::result::Result<Task<Self>, String> {
        self.branch(current, Some(target.seq)).await
    }

    async fn tree_points(
        &self,
        current: &TreeSource,
    ) -> std::result::Result<Vec<PickerRow<TreeTarget>>, String> {
        let dir = self.setup.home.sessions();
        let source = current.clone();
        tokio::task::spawn_blocking(move || tree::points(source, dir))
            .await
            .map_err(|err| err.to_string())?
    }

    async fn tree(
        &self,
        current: &Session,
        target: &TreeTarget,
    ) -> std::result::Result<Task<Self>, String> {
        let dir = self.setup.home.sessions();
        let point = target.clone();
        let row = tokio::task::spawn_blocking(move || tree::target(&dir, point))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        self.open_target(current, row)
            .await
            .map_err(|err| err.to_string())
    }

    async fn clone_session(&self, current: &Session) -> std::result::Result<Task<Self>, String> {
        self.branch(current, None).await
    }
}

#[cfg(test)]
mod tests;
