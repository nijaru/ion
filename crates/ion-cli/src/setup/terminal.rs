use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ion_coding::{
    auth::{AuthStore, CODEX_PROVIDER_ID},
    config::{CODEX_MODELS, ConfigError, Route, UiSettings},
    mcp::McpManager,
};
use ion_core::SqliteHistory;
use ion_runtime::Session;
use ion_tui::{ModelMeta, ModelPricing, ModelRoute, PickerRow, TuiHost, UiPrefs};
use ion_wire::{Effort, ModelRef};

use crate::{Result, args::Cli, auth};

use super::{Setup, build_provider, discover, input, model_ref, profile::Options, saved, select};

pub(super) mod sessions;
use sessions::{journal_path, recent};

pub struct Host<'a> {
    setup: &'a Setup,
    mcp: Option<&'a Arc<McpManager>>,
    cli: &'a Cli,
    prefs: Cell<UiPrefs>,
    discovered: Mutex<BTreeMap<String, Route>>,
}

impl<'a> Host<'a> {
    pub fn new(setup: &'a Setup, mcp: Option<&'a Arc<McpManager>>, cli: &'a Cli) -> Self {
        let cfg = &setup.cfg;
        let prefs = UiPrefs {
            group_tools: cfg.ui.group_tools,
            inline_diffs: cfg.ui.inline_diffs,
            show_tokens: cfg.ui.show_tokens,
            show_cache_hit: cfg.ui.show_cache_hit,
            show_thinking: cfg.ui.show_thinking,
            auto_compact: cfg.compaction.enabled,
        };
        Self {
            setup,
            mcp,
            cli,
            prefs: Cell::new(prefs),
            discovered: Mutex::default(),
        }
    }

    fn route(&self, id: &str) -> Option<Route> {
        let (provider, model) = id.split_once('/')?;
        let s = self.setup;
        let cfg = s.home.load().ok();
        let discovered = self.discovered.lock().ok()?.get(id).cloned();
        let configured = cfg
            .as_ref()
            .and_then(|cfg| saved(cfg, provider, model))
            .or_else(|| saved(&s.cfg, provider, model));
        if let Some(mut route) = configured.cloned() {
            if route.context_window.is_none()
                && let Some(found) = discovered.filter(|r| discover::same_endpoint(&route, r))
            {
                route.context_window = found.context_window;
            }
            return Some(route);
        }
        discovered.or_else(|| select(&s.cfg, Some(id)).ok())
    }

    fn resolve_model(&self, id: &str) -> std::result::Result<ModelRoute, String> {
        let route = self
            .route(id)
            .ok_or_else(|| format!("unknown route {id}; configure it with ion use"))?;
        let client = build_provider(&self.setup.home, &route).map_err(|err| err.to_string())?;
        Ok((client, model_ref(route)))
    }

    async fn open_at(&self, current: &Session, id: Option<&str>) -> Result<Session> {
        let settings = current.settings().await?;
        let path = id
            .map(|id| journal_path(&self.setup.home.sessions(), id))
            .transpose()?;
        let mut setup = self.setup.clone();
        let model = if let Some(path) = &path {
            let path = path.clone();
            tokio::task::spawn_blocking(move || -> Result<Option<ModelRef>> {
                let head = SqliteHistory::open(path)?.head()?;
                Ok(head
                    .active
                    .as_ref()
                    .and_then(|a| a.authority())
                    .map(|a| a.model().clone()))
            })
            .await??
            .unwrap_or(settings.model)
        } else {
            settings.model
        };
        if setup.model != model {
            let (provider, model) = self.resolve_model(&route_id(&model)).map_err(input)?;
            setup.client = provider;
            setup.model = model;
        }
        let route = self.route(&route_id(&setup.model));
        let window = route.as_ref().and_then(Route::effective_context_window);
        let opts = Options::from(self.cli);
        let setup = tokio::task::spawn_blocking(move || -> Result<_> {
            let cfg = setup.home.load()?;
            if cfg.compaction != setup.cfg.compaction {
                setup.cfg = Arc::new(cfg);
                setup.opts = opts;
                setup
                    .opts
                    .prepare(&setup.cfg.compaction, window, setup.resolver())?;
            } else {
                setup
                    .opts
                    .set_context_window(setup.opts.context_window(&cfg.compaction, window));
            }
            setup.opts.effort = settings.effort;
            Ok(setup)
        })
        .await??;
        setup
            .open_at(
                Some(settings.cwd),
                self.cli.no_session && path.is_none(),
                path,
                id.is_some(),
                self.mcp,
            )
            .await
    }
}

impl TuiHost for Host<'_> {
    async fn discover_files(&self, cwd: PathBuf) -> Vec<String> {
        tokio::task::spawn_blocking(move || workspace_files(&cwd))
            .await
            .unwrap_or_default()
    }

    fn models(&self) -> Vec<PickerRow<String>> {
        let mut seen = BTreeSet::new();
        let s = self.setup;
        let live = s.home.load().ok();
        let cached = self
            .discovered
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default();
        let cfg = live.as_ref().unwrap_or(&s.cfg);
        let codex = AuthStore::new(s.home.clone()).status().is_usable();
        let available = |route: &Route| {
            (route.provider != CODEX_PROVIDER_ID || codex) && s.home.resolve_endpoint(route).is_ok()
        };
        let mut rows: Vec<_> = [cfg, &s.cfg]
            .into_iter()
            .flat_map(|cfg| cfg.routes.iter().chain(&cfg.active))
            .chain(cached.values())
            .map(|route| (route_key(route), route))
            .filter(|(id, _)| seen.insert(id.clone()))
            .map(|(id, route)| PickerRow {
                label: id.clone(),
                id,
                available: available(saved(cfg, &route.provider, &route.model).unwrap_or(route)),
            })
            .collect();
        let id = route_id(&s.model);
        if seen.insert(id.clone()) {
            rows.push(PickerRow {
                available: self.route(&id).as_ref().is_some_and(available),
                label: id.clone(),
                id,
            });
        }
        if codex {
            for (model, _) in CODEX_MODELS {
                let id = format!("{CODEX_PROVIDER_ID}/{model}");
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

    async fn discover_models(&self) -> Vec<PickerRow<String>> {
        let home = self.setup.home.clone();
        let Ok(Ok(cfg)) = tokio::task::spawn_blocking(move || home.load()).await else {
            return Vec::new();
        };
        let routes: Vec<_> = cfg.active.iter().chain(&cfg.routes).cloned().collect();
        let found = discover::models(&self.setup.home, &routes).await;
        let Ok(mut cache) = self.discovered.lock() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        for route in found {
            let id = route_key(&route);
            if saved(&cfg, &route.provider, &route.model)
                .is_none_or(|r| discover::same_endpoint(r, &route))
                && seen.insert(id.clone())
            {
                cache.insert(id.clone(), route);
                rows.push(PickerRow {
                    label: id.clone(),
                    id,
                    available: true,
                });
            }
        }
        rows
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

    fn ui_prefs(&self) -> UiPrefs {
        self.prefs.get()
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
                };
                cfg.compaction.enabled = prefs.auto_compact;
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        self.prefs.set(prefs);
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.setup.opts.read_only
    }

    fn model_meta(&self, model: &ModelRef) -> ModelMeta {
        let route = self.route(&route_id(model));
        let window = route.as_ref().and_then(Route::effective_context_window);
        let s = self.setup;
        ModelMeta {
            context_window: s.opts.context_window(&s.cfg.compaction, window),
            default_effort: route.as_ref().and_then(|r| r.default_effort),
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

    fn model(&self, id: &str) -> std::result::Result<ModelRoute, String> {
        self.resolve_model(id)
    }

    fn save_active_model(&self, id: &str) -> std::result::Result<(), String> {
        let route = self
            .route(id)
            .ok_or_else(|| format!("unknown route {id}"))?;
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                let route = saved(cfg, &route.provider, &route.model)
                    .cloned()
                    .unwrap_or(route);
                store_route(cfg, &route);
                cfg.active = Some(route);
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    fn save_model_effort(
        &self,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        let id = route_id(model);
        let route = self
            .route(&id)
            .ok_or_else(|| format!("unknown route {id}"))?;
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                let mut route = saved(cfg, &route.provider, &route.model)
                    .cloned()
                    .unwrap_or(route);
                route.default_effort = effort;
                if cfg
                    .active
                    .as_ref()
                    .is_some_and(|r| r.provider == route.provider && r.model == route.model)
                {
                    cfg.active = Some(route.clone());
                }
                store_route(cfg, &route);
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    async fn sessions(
        &self,
        cwd: Option<PathBuf>,
    ) -> std::result::Result<Vec<PickerRow<String>>, String> {
        let dir = self.setup.home.sessions();
        tokio::task::spawn_blocking(move || recent(&dir, cwd.as_deref(), 50))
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
        id: Option<&str>,
    ) -> std::result::Result<Session, String> {
        self.open_at(current, id)
            .await
            .map_err(|err| err.to_string())
    }
}

fn workspace_files(cwd: &Path) -> Vec<String> {
    const FILES: usize = 2_000;
    const ENTRIES: usize = 16_000;
    const DEPTH: usize = 32;
    const SKIP: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "__pycache__",
        "dist",
        "build",
    ];

    let mut files = Vec::new();
    let Ok(root) = fs::read_dir(cwd) else {
        return files;
    };
    let mut dirs = vec![(String::new(), root)];
    for _ in 0..ENTRIES {
        let depth = dirs.len();
        let Some((prefix, entries)) = dirs.last_mut() else {
            break;
        };
        let Some(entry) = entries.next() else {
            dirs.pop();
            continue;
        };
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if SKIP.contains(&name.as_str()) || name.chars().any(char::is_control) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = format!("{prefix}{name}");
        if kind.is_file() {
            files.push(path);
            if files.len() == FILES {
                break;
            }
        } else if kind.is_dir()
            && depth < DEPTH
            && let Ok(dir) = fs::read_dir(entry.path())
        {
            dirs.push((format!("{path}/"), dir));
        }
    }
    files.sort_unstable();
    files
}

fn route_key(route: &Route) -> String {
    format!("{}/{}", route.provider, route.model)
}

fn store_route(cfg: &mut super::Config, route: &Route) {
    if let Some(prev) = cfg
        .routes
        .iter_mut()
        .find(|r| r.provider == route.provider && r.model == route.model)
    {
        *prev = route.clone();
    } else {
        cfg.routes.push(route.clone());
    }
}

fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}

#[cfg(test)]
mod tests;
