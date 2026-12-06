use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use ion_coding::{
    config::{ConfigError, Route, UiSettings},
    mcp::McpManager,
};
use ion_core::{Entry, Seq, SqliteHistory};
use ion_runtime::{HttpProvider, Session};
use ion_tui::{
    ModelMeta, ModelPricing, ModelRoute, PickerRow, StatusOptions, ToolDisplay, TuiHost,
};
use ion_wire::{ContentPart, ModelRef};

use crate::Result;

use super::{Setup, input, model_ref, saved, select};

pub struct Host<'a> {
    setup: &'a Setup,
    mcp: Option<&'a Arc<McpManager>>,
    ephemeral: bool,
}

impl<'a> Host<'a> {
    pub fn new(setup: &'a Setup, mcp: Option<&'a Arc<McpManager>>, ephemeral: bool) -> Self {
        Self {
            setup,
            mcp,
            ephemeral,
        }
    }

    fn ui(&self) -> UiSettings {
        let s = self.setup;
        if s.home.path().join("config.json").is_file() {
            s.home.load().map_or(s.cfg.ui, |cfg| cfg.ui)
        } else {
            s.cfg.ui
        }
    }

    fn save_ui(&self, update: impl FnOnce(&mut UiSettings)) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                update(&mut cfg.ui);
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    fn route(&self, id: &str) -> Option<Route> {
        let (provider, model) = id.split_once('/')?;
        let s = self.setup;
        s.home
            .load()
            .ok()
            .and_then(|cfg| saved(&cfg, provider, model).cloned())
            .or_else(|| select(&s.cfg, Some(id)).ok())
    }

    fn resolve_model(&self, id: &str) -> std::result::Result<(ModelRoute, Route), String> {
        let route = self
            .route(id)
            .ok_or_else(|| format!("unknown route {id}; configure it with ion use"))?;
        let endpoint = self
            .setup
            .home
            .resolve_endpoint(&route)
            .map_err(|err| err.to_string())?;
        let client = HttpProvider::new(endpoint).map_err(|err| err.to_string())?;
        Ok(((Arc::new(client), model_ref(route.clone())), route))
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
            let ((provider, model), _) = self.resolve_model(&route_id(&model)).map_err(input)?;
            setup.client = provider;
            setup.model = model;
        }
        setup
            .opts
            .set_context_window(self.model_meta(&setup.model).context_window);
        setup.opts.effort = settings.effort;
        setup
            .open_at(
                Some(settings.cwd),
                self.ephemeral && path.is_none(),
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
        let live_routes = live
            .as_ref()
            .into_iter()
            .flat_map(|c| c.active.iter().chain(&c.routes));
        live_routes
            .chain(s.cfg.active.iter().chain(&s.cfg.routes))
            .map(|r| format!("{}/{}", r.provider, r.model))
            .chain([route_id(&s.model)])
            .filter(|id| seen.insert(id.clone()))
            .map(|id| {
                let route = live
                    .as_ref()
                    .and_then(|c| select(c, Some(&id)).ok())
                    .or_else(|| select(&s.cfg, Some(&id)).ok());
                let available = route.is_some_and(|r| s.home.resolve_endpoint(&r).is_ok());
                PickerRow {
                    label: id.clone(),
                    id,
                    available,
                }
            })
            .collect()
    }

    fn tool_display(&self) -> ToolDisplay {
        let ui = self.ui();
        ToolDisplay {
            grouped: ui.group_tools,
            inline_diffs: ui.inline_diffs,
        }
    }

    fn save_tool_display(&self, display: ToolDisplay) -> std::result::Result<(), String> {
        self.save_ui(|ui| {
            ui.group_tools = display.grouped;
            ui.inline_diffs = display.inline_diffs;
        })
    }

    fn status_options(&self) -> StatusOptions {
        let ui = self.ui();
        StatusOptions {
            show_tokens: ui.show_tokens,
            show_cache_hit: ui.show_cache_hit,
        }
    }

    fn save_status_options(&self, opts: StatusOptions) -> std::result::Result<(), String> {
        self.save_ui(|ui| {
            ui.show_tokens = opts.show_tokens;
            ui.show_cache_hit = opts.show_cache_hit;
        })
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
        let (resolved, route) = self.resolve_model(id)?;
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                if let Some(prev) = cfg
                    .routes
                    .iter_mut()
                    .find(|r| r.provider == route.provider && r.model == route.model)
                {
                    *prev = route.clone();
                } else {
                    cfg.routes.push(route.clone());
                }
                cfg.active = Some(route.clone());
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        Ok(resolved)
    }

    async fn sessions(&self) -> std::result::Result<Vec<PickerRow<String>>, String> {
        let dir = self.setup.home.sessions();
        tokio::task::spawn_blocking(move || recent(&dir))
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

fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}

fn journal_path(dir: &Path, id: &str) -> Result<PathBuf> {
    let path = Path::new(id);
    if path.file_name().is_none_or(|name| name != id)
        || path.extension().is_none_or(|ext| ext != "db")
    {
        return Err(input("Invalid saved session").into());
    }
    Ok(dir.join(path))
}

fn recent(dir: &Path) -> io::Result<Vec<PickerRow<String>>> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files: Vec<_> = files
        .filter_map(|file| {
            let file = file.ok()?;
            let path = file.path();
            let id = file.file_name().into_string().ok()?;
            if path.extension()? != "db" || !file.file_type().ok()?.is_file() {
                return None;
            }
            let modified = file.metadata().ok()?.modified().ok()?;
            let wal = dir.join(format!("{id}-wal"));
            let modified = wal
                .metadata()
                .and_then(|m| m.modified())
                .map_or(modified, |t| t.max(modified));
            Some((modified, id, path))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let now = SystemTime::now();
    let rows = files
        .into_iter()
        .take(50)
        .filter_map(|(modified, id, path)| {
            let history = SqliteHistory::open(path).ok()?;
            let head = history.head().ok()?;
            let short: String = head
                .session
                .0
                .rsplit('-')
                .next()
                .unwrap_or(&head.session.0)
                .chars()
                .take(8)
                .collect();
            let modified = head
                .last_activity_ms
                .and_then(|t| UNIX_EPOCH.checked_add(std::time::Duration::from_millis(t.0)))
                .map_or(modified, |t| t.max(modified));
            let age = age(now, modified);
            let mut label = format!("{short} · {age}");
            if let Some(Entry::TurnStarted { input, .. }) = history
                .page(Seq(0), 1)
                .ok()?
                .into_iter()
                .next()
                .map(|rec| rec.entry)
                && let Some(preview) = input.parts.iter().find_map(|p| match p {
                    ContentPart::Text(s) => s.trim().lines().next(),
                    _ => None,
                })
            {
                label.push_str(" · ");
                label.extend(preview.chars().take(100));
            }
            Some(PickerRow {
                id,
                label,
                available: true,
            })
        })
        .collect();
    Ok(rows)
}

fn age(now: SystemTime, modified: SystemTime) -> String {
    let secs = now.duration_since(modified).unwrap_or_default().as_secs();
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

#[cfg(test)]
mod tests;
