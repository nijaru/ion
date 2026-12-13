use std::{
    cell::{Cell, RefCell},
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use ion_coding::{
    auth::CODEX_PROVIDER_ID,
    config::{ConfigError, Provider, Route, default_model},
};
use ion_core::{Seq, SessionId, SqliteHistory};
use ion_runtime::{RuntimeError, Session};
use ion_tui::{
    ForkTarget, ModelMeta, ModelPricing, ModelRoute, ModelSwitch, PickerRow, SessionRows,
    SessionTarget, SkillCommand, TreeSource, TreeTarget, TuiHost, UNCONFIGURED_PROVIDER, UiPrefs,
    unavailable_route,
};
use ion_wire::{Effort, ModelRef};

use crate::{
    Result,
    args::{Cli, Tuning},
    auth,
};

use super::{
    Open, Setup, Target, ToolScope, build_provider, credential_names, discover, input, model_ref,
    reopen::{Saved, fork_journal, route_id},
};

mod files;
mod models;
pub(super) mod sessions;
mod tools;
mod tree;
use files::workspace_files;
use sessions::recent;

pub struct Host<'a> {
    setup: &'a Setup,
    scope: &'a RefCell<ToolScope>,
    cli: &'a Cli,
    tuning: RefCell<Tuning>,
    prefs: Cell<UiPrefs>,
    subagents: Cell<Option<bool>>,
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
            subagents: Cell::new(None),
            discovered: Mutex::default(),
        }
    }

    fn route(&self, id: &str) -> Option<Route> {
        let (provider, model) = id.split_once('/')?;
        self.route_in(&self.setup.home.load().ok()?, provider, model)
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
        self.child_env(&cfg, route.as_ref());
        let route =
            route.ok_or_else(|| input(format!("unknown route {id}; configure it with ion use")))?;
        Ok((cfg, route))
    }

    fn meta(&self, route: Option<&Route>) -> ModelMeta {
        let window = route.and_then(Route::effective_context_window);
        let s = self.setup;
        let cfg = s.home.load().ok();
        let compaction = cfg
            .as_ref()
            .map_or(&s.cfg.compaction, |cfg| &cfg.compaction);
        ModelMeta {
            context_window: s.opts.context_window(compaction, window),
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

    fn remember(&self, selected: Route) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                let current = self.route_in(cfg, &selected.provider, &selected.model);
                if current.as_ref() != Some(&selected) {
                    return Err(input("route changed during selection").into());
                }
                cfg.select_route(selected);
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    /// Canonicalize a forked/cloned journal, read its workspace, and open
    /// it through the saved-session binding (`Setup::open` revalidates).
    async fn open_forked(
        &self,
        current: &Session,
        dst: PathBuf,
        new_id: SessionId,
        through: Seq,
    ) -> std::result::Result<Session, String> {
        let row = tokio::task::spawn_blocking(move || -> Result<_> {
            let path = std::fs::canonicalize(dst)?;
            let workspace = SqliteHistory::open(&path)?.header()?.workspace;
            Ok(SessionTarget {
                path,
                id: new_id,
                rev: through,
                named: false,
                workspace,
            })
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
        self.open_at(current, Some(&row))
            .await
            .map_err(|err| err.to_string())
    }

    async fn open_at(&self, current: &Session, id: Option<&SessionTarget>) -> Result<Session> {
        let settings = current.settings().await?;
        let mut setup = self.setup.clone();
        setup.opts.tuning = self.tuning.borrow().clone();
        setup.opts.subagents = self.subagents.get();
        let cwd = settings.cwd;
        let (cwd, target) = if let Some(target) = id.cloned() {
            let dir = setup.home.sessions();
            tokio::task::spawn_blocking(move || -> Result<_> {
                if target.path.parent() != Some(dir.canonicalize()?.as_path())
                    || target.path.extension().is_none_or(|e| e != "db")
                {
                    return Err(input("Invalid saved session").into());
                }
                let (cwd, saved) = Saved::selected(&target, cwd)?;
                Ok((cwd, Target::Existing(target.path, saved)))
            })
            .await??
        } else {
            (
                cwd,
                if self.cli.no_session {
                    Target::Memory
                } else {
                    Target::New(None)
                },
            )
        };
        let cfg = setup.home.load()?;
        let explicit = id.and(self.cli.model.as_deref());
        let binding = target.saved().and_then(|s| s.model.as_ref());
        let model = if let Some(binding) = binding.filter(|b| b.wins(explicit)) {
            Some(binding.model().clone())
        } else if let Some(spec) = explicit {
            Some(model_ref(&super::select(&cfg, Some(spec))?))
        } else if id.is_none() && !settings.model_available {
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
        setup.opts.effort = if setup.model == settings.model {
            settings.effort
        } else {
            match self.cli.tuning.thinking {
                Some(level) => level.effort(),
                None => route.as_ref().and_then(Route::supported_default_effort),
            }
        };
        setup.env = self.child_env(&cfg, route.as_ref());
        setup.cfg = Arc::new(cfg);
        setup
            .opts
            .prepare_compaction(&setup.cfg.compaction, window, setup.summarizer(true))?;
        let changed = setup.env != self.scope.borrow().env;
        let mcp = if changed {
            setup.mcp_cfg = self.load_mcp()?;
            setup.mcp()
        } else {
            self.scope.borrow().mcp()
        };
        let next = setup
            .open(
                Open {
                    cwd: Some(cwd),
                    target,
                },
                mcp.as_ref(),
            )
            .await?;
        if changed {
            let prev = self.scope.borrow().mcp();
            if let Some(prev) = prev
                && let Err(err) = prev.close().await
            {
                next.close().await?;
                return Err(err.into());
            }
            let mut scope = self.scope.borrow_mut();
            scope.mcp_cfg = setup.mcp_cfg;
            scope.env = setup.env;
            scope.mcp = mcp;
        }
        self.scope
            .borrow_mut()
            .defaults
            .clone_from(&setup.cfg.default_tools);
        Ok(next)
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

    async fn discover_files(&self, cwd: PathBuf) -> Vec<String> {
        tokio::task::spawn_blocking(move || workspace_files(&cwd))
            .await
            .unwrap_or_default()
    }

    fn models(&self) -> std::result::Result<Vec<PickerRow<String>>, String> {
        let cfg = self.setup.home.load().map_err(|err| err.to_string())?;
        Ok(self.model_rows(&cfg))
    }

    fn execution_summary(&self) -> Option<&str> {
        Some("unsandboxed host (tool restrictions and worktrees are not sandboxes)")
    }

    fn cycle_models(&self) -> std::result::Result<Vec<PickerRow<String>>, String> {
        let cfg = self.setup.home.load().map_err(|err| err.to_string())?;
        let scope = if self.cli.models.is_empty() {
            &cfg.enabled_models
        } else {
            &self.cli.models
        };
        Ok(models::cycle_order(self.model_rows(&cfg), scope))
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
        auth::logout_provider(&self.setup.home, provider)
            .await
            .map_err(|err| err.to_string())
    }

    async fn reload(&self, session: &Session) -> std::result::Result<(), String> {
        self.reload_resources(session).await
    }

    fn ui_prefs(&self) -> UiPrefs {
        self.prefs.get()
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
        let route = self.route(&route_id(model));
        self.meta(route.as_ref())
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

    async fn model(&self, id: &str) -> std::result::Result<ModelRoute, String> {
        let (_, route) = self.configured(id).map_err(|e| e.to_string())?;
        self.client(&route)
    }

    async fn reload_model(
        &self,
        session: &Session,
        (client, model): ModelRoute,
        summary: bool,
    ) -> std::result::Result<(), RuntimeError> {
        let cfg = self
            .setup
            .home
            .load()
            .map_err(|err| RuntimeError::InvalidConfig(err.to_string()))?;
        let route = self.route_in(&cfg, &model.provider.0, &model.model.0);
        let (tools, next) = self.prepare_tools(session, cfg, route.as_ref())?;
        let out = if summary {
            session
                .set_compaction_provider(Some((client, model)), tools)
                .await
        } else {
            session.reload_provider(model, client, tools).await
        };
        let retired = self.retire(next, out.is_ok()).await;
        out?;
        retired?;
        Ok(())
    }

    fn model_credential_env(
        &self,
        model: &ModelRef,
    ) -> std::result::Result<Option<String>, String> {
        let id = route_id(model);
        let route = self
            .route(&id)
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
    ) -> std::result::Result<ModelSwitch, String> {
        let (cfg, route) = self.configured(id).map_err(|e| e.to_string())?;
        let client = self.client(&route)?;
        let (tools, next) = self
            .prepare_tools(session, cfg, Some(&route))
            .map_err(|e| e.to_string())?;
        let selected = ModelSwitch::apply(session, client, self.meta(Some(&route)), tools).await;
        let retired = self
            .retire(next, selected.is_ok())
            .await
            .map_err(|e| e.to_string());
        match selected {
            Ok(mut selected) => {
                selected.saved = self.remember(route);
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
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                let mut route = self
                    .route_in(cfg, &model.provider.0, &model.model.0)
                    .ok_or_else(|| super::input(format!("unknown route {}", route_id(model))))?;
                if let Some(level) = effort
                    && !route.supported_efforts().contains(&level)
                {
                    return Err(super::input(format!(
                        "Thinking level {} is unsupported by this model",
                        level.label()
                    ))
                    .into());
                }
                route.default_effort = effort;
                cfg.update_route(route);
                Ok(())
            })
            .map_err(|err| err.to_string())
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
    ) -> std::result::Result<Session, String> {
        self.open_at(current, id)
            .await
            .map_err(|err| err.to_string())
    }

    async fn fork(
        &self,
        current: &Session,
        target: &ForkTarget,
    ) -> std::result::Result<Session, String> {
        let binding = current
            .history_binding()
            .ok_or_else(|| "Forking requires a saved session".to_string())?;
        let dir = self.setup.home.sessions();
        let target_seq = target.seq;
        let (dst, new_id, through) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let src = binding.path();
                let history = binding.open().map_err(|err| err.to_string())?;
                let before = Seq(target_seq.0.saturating_sub(1));
                let through = history
                    .settled_signatures(before)
                    .map_err(|err| err.to_string())?
                    .last()
                    .map_or(Seq(0), |(rev, _)| *rev);
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                let (dst, new_id) = fork_journal(src, &dir, &cut)?;
                Ok((dst, new_id, through))
            })
            .await
            .map_err(|err| err.to_string())??;
        self.open_forked(current, dst, new_id, through).await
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
    ) -> std::result::Result<Session, String> {
        let dir = self.setup.home.sessions();
        let src = target.journal.clone();
        let through = target.through;
        let session = target.session.clone();
        let sig = target.sig;
        let (dst, new_id) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let history = SqliteHistory::open(&src).map_err(|err| err.to_string())?;
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                if cut.session != session || cut.digest != sig {
                    return Err("Tree point changed; list sessions again".into());
                }
                // The picker already prefers an existing journal at this cut.
                if history.rev().map_err(|err| err.to_string())? == through {
                    return Ok((src, cut.session));
                }
                fork_journal(&src, &dir, &cut)
            })
            .await
            .map_err(|err| err.to_string())??;
        self.open_forked(current, dst, new_id, through).await
    }

    async fn clone_session(&self, current: &Session) -> std::result::Result<Session, String> {
        let binding = current
            .history_binding()
            .ok_or_else(|| "Cloning requires a saved session".to_string())?;
        let dir = self.setup.home.sessions();
        let (dst, new_id, through) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let src = binding.path();
                let history = binding.open().map_err(|err| err.to_string())?;
                let through = history.rev().map_err(|err| err.to_string())?;
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                let (dst, new_id) = fork_journal(src, &dir, &cut)?;
                Ok((dst, new_id, through))
            })
            .await
            .map_err(|err| err.to_string())??;
        self.open_forked(current, dst, new_id, through).await
    }
}

#[cfg(test)]
mod tests;
