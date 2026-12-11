use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use ion_coding::{
    auth::{AuthStore, CODEX_PROVIDER_ID},
    config::{ConfigError, PROVIDERS, Provider, Route, UiSettings, catalog_models, default_model},
};
use ion_core::{
    Entry, PromptOrigin, Seq, SessionId, SqliteHistory, SqliteJournal, WallMs,
    sqlite::{Lineage, SessionHeader},
};
use ion_runtime::{RuntimeError, Session};
use ion_tui::{
    ForkTarget, ModelMeta, ModelPricing, ModelRoute, ModelSwitch, PickerRow, SessionRows,
    SessionTarget, SkillCommand, TreeSource, TreeTarget, TuiHost, UNCONFIGURED_PROVIDER, UiPrefs,
    unavailable_route,
};
use ion_wire::{Effort, ModelRef};

use crate::{Result, args::Cli, auth};

use super::{
    Setup, ToolScope, build_provider, credential_names, discover, input, model_ref,
    reopen::{Saved, route_id},
};

mod files;
pub(super) mod sessions;
mod tools;
use files::workspace_files;
use sessions::recent;

pub struct Host<'a> {
    setup: &'a Setup,
    scope: &'a RefCell<ToolScope>,
    cli: &'a Cli,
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
            prefs: Cell::new(prefs),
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
        Ok((client, model_ref(route.clone())))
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
    /// it through the saved-session binding (`open_at` revalidates).
    async fn open_forked(
        &self,
        current: &Session,
        dst: PathBuf,
        new_id: SessionId,
        through: Seq,
    ) -> std::result::Result<Session, String> {
        let dst = tokio::task::spawn_blocking(move || std::fs::canonicalize(dst))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        let header_dst = dst.clone();
        let workspace = tokio::task::spawn_blocking(move || {
            SqliteHistory::open(&header_dst)
                .and_then(|h| h.header())
                .map(|h| h.workspace)
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
        let row = SessionTarget {
            path: dst,
            id: new_id,
            rev: through,
            workspace,
        };
        self.open_at(current, Some(&row))
            .await
            .map_err(|err| err.to_string())
    }

    async fn open_at(&self, current: &Session, id: Option<&SessionTarget>) -> Result<Session> {
        let settings = current.settings().await?;
        let path = id.map(|t| t.path.clone());
        let mut setup = self.setup.clone();
        let cwd = settings.cwd;
        let (cwd, saved) = if let Some(target) = id.cloned() {
            let dir = setup.home.sessions();
            tokio::task::spawn_blocking(move || -> Result<_> {
                if target.path.parent() != Some(dir.canonicalize()?.as_path())
                    || target.path.extension().is_none_or(|e| e != "db")
                {
                    return Err(input("Invalid saved session").into());
                }
                let (cwd, saved) = Saved::selected(&target, cwd)?;
                Ok((cwd, Some(saved)))
            })
            .await??
        } else {
            (cwd, None)
        };
        let cfg = setup.home.load()?;
        let explicit = id.and(self.cli.model.as_deref());
        let binding = saved.as_ref().and_then(|s| s.model.as_ref());
        let model = if let Some(binding) = binding.filter(|b| b.wins(explicit)) {
            Some(binding.model().clone())
        } else if let Some(spec) = explicit {
            Some(model_ref(super::select(&cfg, Some(spec))?))
        } else if id.is_none() && !settings.model_available {
            cfg.active.clone().map(model_ref)
        } else {
            (settings.model.provider.0 != UNCONFIGURED_PROVIDER).then_some(settings.model.clone())
        };
        let route = model
            .as_ref()
            .and_then(|m| self.route_in(&cfg, &m.provider.0, &m.model.0));
        (setup.client, setup.model) = route
            .as_ref()
            .and_then(|r| {
                build_provider(&setup.home, r)
                    .ok()
                    .map(|p| (p, model_ref(r.clone())))
            })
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
            .open_at(
                Some(cwd),
                self.cli.no_session && path.is_none(),
                path,
                saved.as_ref(),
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
            scope.env = setup.env;
            scope.mcp = mcp;
        }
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

    fn models(&self) -> Vec<PickerRow<String>> {
        let mut seen = BTreeSet::new();
        let s = self.setup;
        let Ok(cfg) = s.home.load() else {
            return Vec::new();
        };
        let cached: Vec<_> = match self.discovered.lock() {
            Ok(cache) => cache.routes(&cfg).cloned().collect(),
            Err(_) => return Vec::new(),
        };
        let codex = AuthStore::new(s.home.clone()).status().is_usable();
        let available = |route: &Route| {
            (route.provider != CODEX_PROVIDER_ID || codex) && s.home.resolve_endpoint(route).is_ok()
        };
        let mut rows: Vec<_> = cfg
            .routes()
            .chain(&cached)
            .filter(|r| !r.provider.is_empty())
            .map(|route| (route_key(route), route))
            .filter(|(id, _)| seen.insert(id.clone()))
            .map(|(id, route)| PickerRow {
                label: id.clone(),
                id,
                available: available(route),
            })
            .collect();
        let id = route_id(&s.model);
        if !s.needs_login() && !s.model.provider.0.is_empty() && seen.insert(id.clone()) {
            rows.push(PickerRow {
                available: self.route(&id).as_ref().is_some_and(available),
                label: id.clone(),
                id,
            });
        }
        for p in &PROVIDERS {
            let ready = if p.is_subscription() {
                codex
            } else {
                s.home
                    .provider_credential(p)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.ready())
            };
            if !ready {
                continue;
            }
            for (model, _) in catalog_models(p.id) {
                let id = format!("{}/{model}", p.id);
                if seen.insert(id.clone()) {
                    rows.push(PickerRow {
                        label: id.clone(),
                        id,
                        available: true,
                    });
                }
            }
        }
        rows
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
        Ok(self
            .models()
            .into_iter()
            .filter(|row| super::Config::model_in_scope(scope, &row.id))
            .collect())
    }

    async fn discover_models(&self) {
        let home = self.setup.home.clone();
        let Ok(Ok(cfg)) = tokio::task::spawn_blocking(move || home.load()).await else {
            return;
        };
        let (generation, routes) = match self.discovered.lock() {
            Ok(mut cache) => cache.begin(&cfg),
            Err(_) => return,
        };
        let found = discover::models(self.setup.home.clone(), routes).await;
        let home = self.setup.home.clone();
        if let Ok(Ok(cfg)) = tokio::task::spawn_blocking(move || home.load()).await
            && let Ok(mut cache) = self.discovered.lock()
        {
            cache.replace(generation, &cfg, found);
        }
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
        let t = &self.cli.tuning;
        self.cli.read_only
            || t.no_tools
            || t.tools.as_deref().is_some_and(|raw| {
                let mut names = raw.split(',').map(str::trim).filter(|n| !n.is_empty());
                !names.clone().any(|n| n.starts_with(['+', '-']))
                    || names.any(|n| matches!(n, "subagent" | "+subagent" | "-subagent"))
            })
            || t.exclude_tools
                .as_deref()
                .is_some_and(|raw| raw.split(',').any(|n| n.trim() == "subagent"))
    }

    async fn set_subagents(
        &self,
        session: &Session,
        enabled: bool,
    ) -> std::result::Result<(), String> {
        self.change_subagents(session, enabled).await
    }

    fn save_ui_prefs(&self, prefs: UiPrefs) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.ui = UiSettings {
                    group_tools: prefs.group_tools,
                    inline_diffs: prefs.inline_diffs,
                    show_tokens: prefs.show_tokens,
                    show_cache_hit: prefs.show_cache_hit,
                    show_thinking: prefs.show_thinking,
                    ..cfg.ui
                };
                if !self.auto_compact_locked() {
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
            .map(route_key)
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
        let src = current
            .history_path()
            .ok_or_else(|| "Forking requires a saved session".to_string())?
            .to_path_buf();
        let dir = self.setup.home.sessions();
        let target_seq = target.seq;
        let source = current.id().clone();
        let (dst, new_id, through) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let history = SqliteHistory::open(&src).map_err(|err| err.to_string())?;
                let before = Seq(target_seq.0.saturating_sub(1));
                let through = history
                    .settled_signatures(before)
                    .map_err(|err| err.to_string())?
                    .last()
                    .map_or(Seq(0), |(rev, _)| *rev);
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                if cut.session != source {
                    return Err("Fork source changed; reopen the session".into());
                }
                let new_id = SessionId(format!("fork-{}", uuid::Uuid::now_v7()));
                let dst = dir.join(format!("{}.db", new_id.0));
                SqliteJournal::fork_journal(&src, &dst, new_id.clone(), &cut)
                    .map_err(|err| err.to_string())?;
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
        let source = current.path.clone();
        let session = current.session.clone();
        tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
            let here = lineage_journal(&source, |_, _| true)
                .filter(|journal| journal.session == session)
                .ok_or_else(|| "Current journal changed; reopen the session".to_string())?;
            let current_sigs: BTreeSet<[u8; 32]> = here.sigs.iter().map(|(_, sig)| *sig).collect();
            let head_sig = here
                .sigs
                .iter()
                .find(|(rev, _)| *rev == here.rev)
                .map(|(_, sig)| *sig);
            let mut by_sig: BTreeMap<[u8; 32], (TreeTarget, bool, Option<WallMs>)> =
                BTreeMap::new();
            let mut add = |journal: &LineageJournal| {
                let same_root = journal.lineage.root == here.lineage.root;
                if !same_root
                    && !journal
                        .sigs
                        .iter()
                        .any(|(rev, sig)| *rev != Seq(0) && current_sigs.contains(sig))
                {
                    return;
                }
                for (through, sig) in &journal.sigs {
                    if Some(*sig) == head_sig || (!same_root && *through == Seq(0)) {
                        continue;
                    }
                    let tip = journal.rev == *through;
                    let replace = match by_sig.get(sig) {
                        Some((old, existing_tip, activity)) => {
                            (tip, journal.last_activity_ms.map(|w| w.0), &journal.path)
                                > (*existing_tip, activity.map(|w| w.0), &old.journal)
                        }
                        None => true,
                    };
                    if !replace {
                        continue;
                    }
                    let i = journal.prompts.partition_point(|(seq, _)| seq <= through);
                    let text = journal
                        .prompts
                        .get(i)
                        .map(|(_, text)| text.clone())
                        .unwrap_or_default();
                    let target = TreeTarget {
                        journal: journal.path.clone(),
                        session: journal.session.clone(),
                        through: *through,
                        sig: sig_hex(sig),
                        text,
                    };
                    by_sig.insert(*sig, (target, tip, journal.last_activity_ms));
                }
            };
            // Explicit --session paths can be outside the default sessions directory.
            add(&here);
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => Some(entries),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.to_string()),
            };
            for entry in entries.into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "db") {
                    continue;
                }
                let Ok(path) = std::fs::canonicalize(path) else {
                    continue;
                };
                if path == here.path {
                    continue;
                }
                let Some(journal) = lineage_journal(&path, |header, lineage| {
                    lineage.root == here.lineage.root
                        || (lineage.legacy
                            && here.lineage.legacy
                            && header.workspace == here.workspace)
                }) else {
                    continue;
                };
                add(&journal);
            }
            let mut rows: Vec<(TreeTarget, Option<WallMs>)> = by_sig
                .into_values()
                .map(|(target, _, activity)| (target, activity))
                .collect();
            rows.sort_by(|a, b| {
                b.1.map(|w| w.0)
                    .cmp(&a.1.map(|w| w.0))
                    .then_with(|| b.0.through.cmp(&a.0.through))
                    .then_with(|| a.0.sig.cmp(&b.0.sig))
            });
            Ok(rows
                .into_iter()
                .map(|(target, _)| {
                    let label = tree_label(&target);
                    PickerRow {
                        id: target,
                        label,
                        available: true,
                    }
                })
                .collect())
        })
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
        let expected = target.clone();
        let (dst, new_id) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let history = SqliteHistory::open(&src).map_err(|err| err.to_string())?;
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                if cut.session != expected.session || sig_hex(&cut.digest) != expected.sig {
                    return Err("Tree point changed; list sessions again".into());
                }
                // The picker already prefers an existing journal at this cut.
                if history.rev().map_err(|err| err.to_string())? == through {
                    return Ok((src, cut.session));
                }
                let new_id = SessionId(format!("fork-{}", uuid::Uuid::now_v7()));
                let dst = dir.join(format!("{}.db", new_id.0));
                SqliteJournal::fork_journal(&src, &dst, new_id.clone(), &cut)
                    .map_err(|err| err.to_string())?;
                Ok((dst, new_id))
            })
            .await
            .map_err(|err| err.to_string())??;
        self.open_forked(current, dst, new_id, through).await
    }

    async fn clone_session(&self, current: &Session) -> std::result::Result<Session, String> {
        let src = current
            .history_path()
            .ok_or_else(|| "Cloning requires a saved session".to_string())?
            .to_path_buf();
        let dir = self.setup.home.sessions();
        let source = current.id().clone();
        let (dst, new_id, through) =
            tokio::task::spawn_blocking(move || -> std::result::Result<_, String> {
                let history = SqliteHistory::open(&src).map_err(|err| err.to_string())?;
                let through = history.rev().map_err(|err| err.to_string())?;
                let cut = history.fork_cut(through).map_err(|err| err.to_string())?;
                if cut.session != source {
                    return Err("Clone source changed; reopen the session".into());
                }
                let new_id = SessionId(format!("fork-{}", uuid::Uuid::now_v7()));
                let dst = dir.join(format!("{}.db", new_id.0));
                SqliteJournal::fork_journal(&src, &dst, new_id.clone(), &cut)
                    .map_err(|err| err.to_string())?;
                Ok((dst, new_id, through))
            })
            .await
            .map_err(|err| err.to_string())??;
        self.open_forked(current, dst, new_id, through).await
    }
}

struct LineageJournal {
    path: PathBuf,
    session: SessionId,
    lineage: Lineage,
    rev: Seq,
    workspace: Option<String>,
    last_activity_ms: Option<WallMs>,
    sigs: Vec<(Seq, [u8; 32])>,
    prompts: Vec<(Seq, String)>,
}

/// One detached journal read for lineage scanning; unreadable journals are
/// skipped by callers rather than failing the whole listing.
fn lineage_journal(
    path: &std::path::Path,
    related: impl FnOnce(&SessionHeader, &Lineage) -> bool,
) -> Option<LineageJournal> {
    let history = SqliteHistory::open(path).ok()?;
    let header = history.header().ok()?;
    let lineage = history.lineage().ok()?;
    if !related(&header, &lineage) {
        return None;
    }
    let mut sigs = history.settled_signatures(header.rev).ok()?;
    sigs.insert(0, (Seq(0), [0; 32]));
    let mut prompts = Vec::new();
    let mut after = Seq(0);
    'scan: while after < header.rev {
        let page = history.page(after, 512).ok()?;
        if page.is_empty() {
            break;
        }
        for rec in &page {
            if rec.seq > header.rev {
                break 'scan;
            }
            let Entry::TurnStarted { input, origin, .. } = &rec.entry else {
                continue;
            };
            if *origin == PromptOrigin::User {
                let text = input
                    .parts
                    .iter()
                    .filter_map(|part| part.text())
                    .collect::<Vec<_>>()
                    .join(" ");
                prompts.push((rec.seq, text));
            }
        }
        after = page.last()?.seq;
    }
    Some(LineageJournal {
        path: std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        session: header.session,
        lineage,
        rev: header.rev,
        workspace: header.workspace,
        last_activity_ms: header.last_activity_ms,
        sigs,
        prompts,
    })
}

fn sig_hex(sig: &[u8; 32]) -> String {
    sig.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn tree_label(target: &TreeTarget) -> String {
    let short: String = target
        .session
        .0
        .rsplit('-')
        .next()
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect();
    let head = target
        .text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(60)
        .collect::<String>();
    if head.is_empty() {
        format!("{short} · (branch tip)")
    } else {
        format!("{short} · {head}")
    }
}

fn route_key(route: &Route) -> String {
    format!("{}/{}", route.provider, route.model)
}

#[cfg(test)]
mod tests;
