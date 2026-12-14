use std::{
    cell::{Cell, RefCell},
    io::{self, IsTerminal},
    path::PathBuf,
    sync::Mutex,
    time::SystemTime,
};

use ion_coding::{
    auth::CODEX_PROVIDER_ID,
    config::{ConfigError, Provider, Route, default_model},
};
use ion_core::{Seq, SqliteHistory};
use ion_runtime::Session;
use ion_tui::{
    ForkTarget, ModelMeta, ModelPricing, ModelRoute, ModelSwitch, PickerRow, SessionRows,
    SessionSwitch, SessionTarget, SkillCommand, TreeSource, TreeTarget, TuiHost,
    UNCONFIGURED_PROVIDER, UiPrefs, unavailable_route,
};
use ion_wire::{Effort, ModelRef};

use crate::{
    Result,
    args::{Cli, Tuning},
    auth,
};

use super::{
    Open, Setup, Target, ToolScope, build_provider, discover, input, model_ref,
    reopen::{branch_target, route_id},
};

mod models;
pub(super) mod sessions;
mod tools;
mod tree;
use sessions::recent;

pub struct Host<'a> {
    setup: &'a Setup,
    scope: &'a RefCell<ToolScope>,
    cli: &'a Cli,
    tuning: RefCell<Tuning>,
    prefs: Cell<UiPrefs>,
    discovered: Mutex<discover::Cache>,
}

fn prefs(cfg: &super::Config) -> UiPrefs {
    UiPrefs {
        group_tools: cfg.ui.group_tools,
        inline_diffs: cfg.ui.inline_diffs,
        show_tokens: cfg.ui.show_tokens,
        show_cache_hit: cfg.ui.show_cache_hit,
        show_thinking: cfg.ui.show_thinking,
        auto_compact: cfg.compaction.enabled,
        default_fullscreen: cfg.ui.fullscreen,
        compaction_hints: cfg.compaction.hints,
        hints_override: None,
        subagents: false,
    }
}

impl<'a> Host<'a> {
    pub fn new(setup: &'a Setup, scope: &'a RefCell<ToolScope>, cli: &'a Cli) -> Self {
        let cfg = &setup.cfg;
        let prefs = prefs(cfg);
        Self {
            setup,
            scope,
            cli,
            tuning: RefCell::new(setup.opts.tuning.clone()),
            prefs: Cell::new(prefs),
            discovered: Mutex::default(),
        }
    }

    fn route(&self, id: &str, summary: bool) -> Option<Route> {
        let (provider, model) = id.split_once('/')?;
        self.scope
            .borrow()
            .current()
            .route(provider, model, summary)
    }

    fn route_in(&self, cfg: &super::Config, provider: &str, model: &str) -> Option<Route> {
        let cache = self.discovered.lock().ok()?;
        let configured = cfg.route(provider, model);
        let found = cache
            .routes(cfg)
            .find(|r| r.provider == provider && r.model == model);
        if let Some(mut route) = configured.cloned() {
            route.context_window = route
                .context_window
                .or(found.and_then(|r| r.context_window));
            return Some(route);
        }
        found
            .cloned()
            .or_else(|| Provider::find(provider).map(|p| p.route(model)))
    }

    fn client(&self, route: &Route) -> std::result::Result<ModelRoute, String> {
        let client = build_provider(&self.setup.home, route).map_err(|err| err.to_string())?;
        Ok((client, model_ref(route)))
    }

    fn configured(&self, id: &str) -> Result<(super::Config, Route)> {
        let cfg = self.setup.home.load()?;
        let route = id
            .split_once('/')
            .and_then(|(p, m)| self.route_in(&cfg, p, m));
        self.scope.borrow_mut().observe(&cfg, route.as_ref());
        let route =
            route.ok_or_else(|| input(format!("unknown route {id}; configure it with ion use")))?;
        Ok((cfg, route))
    }

    fn meta(&self, cfg: &super::Config, route: Option<&Route>) -> ModelMeta {
        let window = route.and_then(Route::effective_context_window);
        ModelMeta {
            context_window: super::profile::context_window(
                self.setup.opts.tuning.context_window,
                window,
                &cfg.compaction,
            ),
            default_effort: route.and_then(Route::supported_default_effort),
            efforts: route.map(Route::supported_efforts),
            pricing: route
                .and_then(|r| r.effective_pricing())
                .map(|p| ModelPricing {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                    cache_write: p.cache_write,
                }),
        }
    }

    fn remember(&self, selected: Route, save: bool) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                let current = self.route_in(cfg, &selected.provider, &selected.model);
                if current.as_ref() != Some(&selected) {
                    return Err(input("route changed during selection").into());
                }
                if save {
                    cfg.select_route(selected);
                } else {
                    cfg.update_route(selected);
                }
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    async fn branch(
        &self,
        current: &Session,
        before: Option<Seq>,
    ) -> std::result::Result<SessionSwitch, String> {
        let binding = current.history_binding().ok_or_else(|| {
            let action = if before.is_some() {
                "Forking"
            } else {
                "Cloning"
            };
            format!("{action} requires a saved session")
        })?;
        let target = tokio::task::spawn_blocking(move || -> Result<_> {
            let history = binding.open()?;
            let through = match before {
                Some(seq) => history
                    .settled_signatures(Seq(seq.0.saturating_sub(1)))?
                    .last()
                    .map_or(Seq(0), |(rev, _)| *rev),
                None => history.rev()?,
            };
            Target::fork(
                binding.path().to_owned(),
                &history,
                history.fork_cut(through)?,
            )
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
        self.open_target(current, target)
            .await
            .map_err(|err| err.to_string())
    }

    async fn open_at(
        &self,
        current: &Session,
        id: Option<&SessionTarget>,
    ) -> Result<SessionSwitch> {
        let target = if let Some(target) = id.cloned() {
            let dir = self.setup.home.sessions();
            tokio::task::spawn_blocking(move || Target::listed(&dir, target)).await??
        } else if self.cli.no_session {
            Target::Memory
        } else {
            Target::New(None)
        };
        self.open_target(current, target).await
    }

    async fn open_target(&self, current: &Session, target: Target) -> Result<SessionSwitch> {
        let settings = current.settings().await?;
        let mut setup = self.setup.clone();
        setup.opts.tuning = self.tuning.borrow().clone();
        setup.opts.subagents = self.scope.borrow().subagents;
        let cwd = target
            .saved()
            .is_none_or(|s| s.cwd.is_none())
            .then_some(settings.cwd);
        let cfg = setup.home.load()?;
        let explicit = target.saved().and(self.cli.model.as_deref());
        let binding = target.saved().and_then(|s| s.model.as_ref());
        let mut suffix = None;
        let model = if let Some(binding) = binding.filter(|b| b.wins(explicit)) {
            Some(binding.model().clone())
        } else if let Some(spec) = explicit {
            let (route, effort) = super::select(&cfg, Some(spec))?;
            suffix = effort;
            Some(model_ref(&route))
        } else if target.saved().is_none() && !settings.model_available {
            cfg.active.as_ref().map(model_ref)
        } else {
            (settings.model.provider.0 != UNCONFIGURED_PROVIDER).then_some(settings.model.clone())
        };
        let route = model
            .as_ref()
            .and_then(|m| self.route_in(&cfg, &m.provider.0, &m.model.0));
        (setup.client, setup.model) = route
            .as_ref()
            .and_then(|r| self.client(r).ok())
            .unwrap_or_else(|| unavailable_route(model));
        let window = route.as_ref().and_then(Route::effective_context_window);
        setup.opts.effort = if setup.model == settings.model && suffix.is_none() {
            settings.effort
        } else {
            match self.cli.tuning.thinking {
                Some(level) => Some(level.effort()),
                None => suffix.or_else(|| route.as_ref().and_then(Route::supported_default_effort)),
            }
        };
        super::check_effort(route.as_ref(), setup.opts.effort)?;
        let resources = self.scope.borrow_mut().prepare(cfg, route.as_ref(), None);
        setup.env = resources.env.clone();
        setup.cfg = resources.cfg.clone();
        setup
            .opts
            .prepare_compaction(&setup.cfg.compaction, window, setup.resolver(true))?;
        let mcp = resources.mcp();
        let next = setup.open(Open { cwd, target }, mcp.as_ref()).await?;
        let mut switch = SessionSwitch::from(next);
        if let Some(prev) = self.scope.borrow_mut().finish(resources, true) {
            switch.retire = Some(Box::pin(async move {
                prev.close().await.map_err(|err| err.to_string())
            }));
        }
        Ok(switch)
    }
}

impl TuiHost for Host<'_> {
    async fn discover_skills(
        &self,
        cwd: PathBuf,
    ) -> std::result::Result<Vec<SkillCommand>, String> {
        let prompt = self.setup.workspace_prompt();
        tokio::task::spawn_blocking(move || {
            prompt
                .skills(&cwd)
                .skills
                .into_iter()
                .filter(|s| {
                    s.name.len() <= 128
                        && !s.name.chars().any(|c| c.is_whitespace() || c.is_control())
                })
                .map(|s| SkillCommand {
                    name: s.name,
                    path: s.path,
                })
                .collect()
        })
        .await
        .map_err(|e| e.to_string())
    }

    async fn expand_skill(
        &self,
        skill: SkillCommand,
        args: String,
    ) -> std::result::Result<String, String> {
        tokio::task::spawn_blocking(move || {
            ion_coding::skills::expand(&skill.path, &skill.name, &args)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    async fn discover_files(&self, cwd: PathBuf, query: String) -> Vec<String> {
        let cancel = ion_runtime::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || ion_coding::workspace_files(&cwd, &query, &cancel))
            .await
            .unwrap_or_default()
    }

    fn models(&self) -> std::result::Result<Vec<PickerRow<String>>, String> {
        self.model_rows(false)
    }

    fn model_candidates(&self) -> std::result::Result<Vec<PickerRow<String>>, String> {
        self.model_rows(true)
    }

    fn execution_summary(&self) -> Option<&str> {
        Some("unsandboxed host (tool restrictions and worktrees are not sandboxes)")
    }

    fn saved_models(&self) -> std::result::Result<Vec<String>, String> {
        Ok(self
            .setup
            .home
            .load()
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
                        "enabled_models changed; reopen /scoped-models".into(),
                    ));
                }
                cfg.enabled_models = models.to_vec();
                Ok(())
            })
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    async fn discover_models(&self) -> std::result::Result<(), String> {
        discover::refresh(&self.setup.home, &self.discovered).await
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
        Ok(if self.setup.home.load().is_err() {
            format!("Cannot load config.json; tools unchanged · {msg}")
        } else {
            msg
        })
    }

    async fn reload(&self, session: &Session) -> std::result::Result<ion_tui::Reload, String> {
        self.reload_resources(session).await
    }

    fn ui_prefs(&self) -> UiPrefs {
        let t = &self.cli.tuning;
        let hints_override = if t.no_compaction || t.no_compaction_hints {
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

    fn subagents_locked(&self) -> bool {
        self.cli.read_only || self.cli.tuning.no_tools
    }

    async fn set_subagents(
        &self,
        session: &Session,
        enabled: bool,
    ) -> std::result::Result<(), String> {
        self.change_subagents(session, enabled).await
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

    fn shell_call(
        &self,
        command: &str,
        include_in_context: bool,
    ) -> Option<ion_core::OperatorCall> {
        (cfg!(unix) && !self.setup.opts.read_only).then(|| ion_core::OperatorCall {
            tool: "bash".into(),
            args: serde_json::json!({"command": command}),
            include_in_context,
        })
    }

    fn read_only(&self) -> bool {
        self.setup.opts.read_only
    }

    fn model_meta(&self, model: &ModelRef) -> ModelMeta {
        let scope = self.scope.borrow();
        let accepted = scope.current();
        let route = accepted.route(&model.provider.0, &model.model.0, false);
        self.meta(&accepted.cfg, route.as_ref())
    }

    fn default_model_for(&self, provider: &str) -> Option<String> {
        if let Some(model) = default_model(provider) {
            return Some(format!("{provider}/{model}"));
        }
        let cfg = self.setup.home.load().ok()?;
        cfg.active
            .iter()
            .chain(&cfg.routes)
            .find(|r| r.provider == provider)
            .map(models::route_key)
    }

    async fn auth_route(&self, id: &str, summary: bool) -> std::result::Result<ModelRoute, String> {
        let route = self
            .route(id, summary)
            .ok_or_else(|| format!("unknown route {id}"))?;
        self.client(&route)
    }

    fn model_credential_env(
        &self,
        model: &ModelRef,
        summary: bool,
    ) -> std::result::Result<Option<String>, String> {
        let id = route_id(model);
        let route = self
            .route(&id, summary)
            .ok_or_else(|| format!("unknown route {id}"))?;
        Ok(self
            .setup
            .home
            .route_credential(&route)
            .map_err(|err| err.to_string())?
            .filter(|c| c.present)
            .map(|c| c.env))
    }

    async fn switch_model(
        &self,
        session: &Session,
        id: &str,
        effort: Option<Effort>,
        save: bool,
    ) -> std::result::Result<ModelSwitch, String> {
        let (cfg, route) = self.configured(id).map_err(|e| e.to_string())?;
        let client = self.client(&route)?;
        let meta = self.meta(&cfg, Some(&route));
        // A discovered endpoint must be resolvable on resume without rediscovery.
        let persist = save
            || super::qualified_route(&cfg, &route.provider, &route.model)
                .ok()
                .as_ref()
                != Some(&route);
        let (tools, next) = self
            .prepare_tools(session, cfg, &route)
            .map_err(|e| e.to_string())?;
        let selected = ModelSwitch::apply(session, client, meta, effort, tools).await;
        let retired = self
            .retire(next, selected.is_ok())
            .await
            .map_err(|e| e.to_string());
        match selected {
            Ok(mut selected) => {
                if persist {
                    selected.saved = self.remember(route, save);
                }
                selected.retired = retired;
                Ok(selected)
            }
            Err(err) => Err(match retired {
                Ok(()) => err,
                Err(cleanup) => format!("{err}; closing unused tools: {cleanup}"),
            }),
        }
    }

    fn save_model_effort(
        &self,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        let saved = self
            .setup
            .home
            .update_config(|cfg| -> Result<Route> {
                let mut route = self
                    .route_in(cfg, &model.provider.0, &model.model.0)
                    .ok_or_else(|| super::input(format!("unknown route {}", route_id(model))))?;
                super::check_effort(Some(&route), effort)?;
                route.default_effort = effort;
                cfg.update_route(route.clone());
                Ok(route)
            })
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().saved_effort(&saved);
        Ok(())
    }

    async fn sessions(&self, cwd: Option<PathBuf>) -> std::result::Result<SessionRows, String> {
        let dir = self.setup.home.sessions();
        let cancel = ion_runtime::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || -> io::Result<SessionRows> {
            let rows = recent(&dir, cwd.as_deref(), &cancel)?;
            let now = SystemTime::now();
            Ok(Box::new(rows.map(move |row| row.row(now))))
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
    }

    async fn workspace_notice(
        &self,
        session: &Session,
    ) -> std::result::Result<Option<String>, String> {
        Setup::workspace_notice(session)
            .await
            .map_err(|err| err.to_string())
    }

    async fn open(
        &self,
        current: &Session,
        id: Option<&SessionTarget>,
    ) -> std::result::Result<SessionSwitch, String> {
        self.open_at(current, id)
            .await
            .map_err(|err| err.to_string())
    }

    async fn fork(
        &self,
        current: &Session,
        target: &ForkTarget,
    ) -> std::result::Result<SessionSwitch, String> {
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
    ) -> std::result::Result<SessionSwitch, String> {
        let dir = self.setup.home.sessions();
        let src = target.journal.clone();
        let through = target.through;
        let session = target.session.clone();
        let sig = target.sig;
        let row = tokio::task::spawn_blocking(move || -> Result<_> {
            let history = SqliteHistory::open(&src)?;
            let cut = history.fork_cut(through)?;
            if cut.session != session || cut.digest != sig {
                return Err(input("Tree point changed; list sessions again").into());
            }
            // The picker already prefers an existing journal at this cut.
            if history.rev()? == through {
                return Target::listed(&dir, branch_target(&src, cut.session, through)?);
            }
            Target::fork(src, &history, cut)
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
        self.open_target(current, row)
            .await
            .map_err(|err| err.to_string())
    }

    async fn clone_session(&self, current: &Session) -> std::result::Result<SessionSwitch, String> {
        self.branch(current, None).await
    }
}

#[cfg(test)]
mod tests;
