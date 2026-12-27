use std::{
    cell::{Cell, RefCell},
    io::{self, IsTerminal},
    path::PathBuf,
    sync::Mutex,
};

use ion_agent::Session;
use ion_ai::{Effort, ModelRef};
use ion_harness::SessionTarget;
use ion_harness::routes::unavailable_route;
use ion_harness::{auth::CODEX_PROVIDER_ID, config::ConfigError};
use ion_tui::PickerRow;
use ion_ui::{
    ForkTarget, ModelCatalog, ModelMeta, ModelSwitch, SessionRows, SkillCommand, Task, TreeSource,
    TreeTarget, TuiHost, UiPrefs,
};

use crate::{
    args::{Cli, Tuning},
    auth,
};

use super::{Setup, ToolScope, build_provider, discover};

mod credentials;
mod models;
mod providers;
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
    discovered: Mutex<discover::Cache>,
    #[cfg(unix)]
    share: RefCell<Option<ion_proto::attach::Share>>,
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
        cfg!(unix) && !self.read_only() && !self.setup.opts.tuning.no_tools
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
            discovered: Mutex::default(),
            #[cfg(unix)]
            share: RefCell::default(),
        }
    }
}

impl TuiHost for Host<'_> {
    fn inbox(&self) -> Option<&ion_agent::DecisionInbox> {
        self.setup.opts.inbox.as_ref()
    }

    #[cfg(unix)]
    fn sharing(&self) -> bool {
        self.share.borrow().is_some()
    }

    #[cfg(unix)]
    async fn share(&self, session: &Session, enable: Option<bool>) -> Result<String, String> {
        use ion_proto::attach::Share;
        if enable == Some(false) {
            let share = self.share.take();
            if let Some(share) = share {
                share.close().await.map_err(|err| err.to_string())?;
            }
            return Ok("Sharing off".into());
        }
        if enable == Some(true) && self.share.borrow().is_none() {
            let share = Share::start(&session.client())
                .await
                .map_err(|err| err.to_string())?;
            self.share.replace(Some(share));
        }
        Ok(match &*self.share.borrow() {
            Some(share) => format!(
                "ion attach {} · read only · /share off stops sharing",
                share.id()
            ),
            None => "Sharing off · /share on shares replies and activity with this OS user".into(),
        })
    }

    async fn close_resources(self) -> Result<(), String> {
        #[cfg(unix)]
        let closed = match self.share.into_inner() {
            Some(share) => share.close().await.map_err(|e| e.to_string()),
            None => Ok(()),
        };
        if let Some(mcp) = self.scope.into_inner().current().mcp() {
            mcp.close().await.map_err(|err| err.to_string())?;
        }
        #[cfg(unix)]
        closed?;
        Ok(())
    }

    fn on_quit(&self, session: &Session) {
        session.request_close(ion_agent::CloseMode::StopAndJoin);
    }

    fn input_history_dir(&self) -> Option<PathBuf> {
        (!self.cli.no_session && self.scope.borrow().current().cfg.ui.input_history)
            .then(|| self.setup.home.path().join("input-history"))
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

    async fn discover_files(&self, cwd: PathBuf, query: String) -> Vec<String> {
        let cancel = ion_agent::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || ion_harness::workspace_files(&cwd, &query, &cancel))
            .await
            .unwrap_or_default()
    }

    fn models(&self) -> std::result::Result<ModelCatalog, String> {
        self.model_rows()
    }

    fn execution_summary(&self) -> Option<&str> {
        Some(if self.setup.opts.tuning.no_tools {
            "No tools"
        } else {
            self.setup.opts.access.summary()
        })
    }

    fn saved_models(&self) -> std::result::Result<Vec<String>, String> {
        Ok(self
            .load_config()
            .map_err(|err| err.to_string())?
            .enabled_models)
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
        discover::refresh(&self.setup.home, &self.discovered, provider.as_deref()).await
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

    async fn reload(&self, session: &Session) -> std::result::Result<ion_ui::Reload, String> {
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

    fn read_only(&self) -> bool {
        self.setup.opts.access == ion_harness::Access::ReadOnly
    }

    fn model_meta(&self, model: &ModelRef) -> ModelMeta {
        let scope = self.scope.borrow();
        let accepted = scope.current();
        let route = accepted.route(&model.provider.0, &model.model.0, false);
        self.meta(&accepted.cfg, route.as_ref())
    }

    fn default_model(&self) -> Option<String> {
        let cfg = self.load_config().ok()?;
        cfg.default_model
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
        id: &str,
        options: ion_ui::ModelOptions,
    ) -> std::result::Result<ModelSwitch, String> {
        self.switch_route(session, id, options).await
    }
    async fn save_model_effort(
        &self,
        session: &Session,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        self.save_effort(session, model, effort).await
    }
    async fn sessions(&self, cwd: Option<PathBuf>) -> std::result::Result<SessionRows, String> {
        self.session_rows(cwd).await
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
