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
use ion_tui::{ModelMeta, ModelPricing, ModelRoute, PickerRow, ToolDisplay, TuiHost};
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
        let s = self.setup;
        let ui = if s.home.path().join("config.json").is_file() {
            s.home.load().map_or(s.cfg.ui, |cfg| cfg.ui)
        } else {
            s.cfg.ui
        };
        ToolDisplay {
            grouped: ui.group_tools,
            inline_diffs: ui.inline_diffs,
        }
    }

    fn save_tool_display(&self, display: ToolDisplay) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.ui = UiSettings {
                    group_tools: display.grouped,
                    inline_diffs: display.inline_diffs,
                };
                Ok(())
            })
            .map_err(|err| err.to_string())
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
mod tests {
    #![allow(clippy::unwrap_used)]

    use clap::Parser;
    use ion_coding::{
        ChildEnv,
        config::{Config, IonHome, Route},
        mcp::McpConfig,
    };
    use ion_runtime::ScriptedProvider;
    use ion_wire::{Effort, Response, StopReason, http::WireFormat};

    use super::*;
    use crate::{
        args::Cli,
        setup::{model_ref, profile::Options},
    };

    #[test]
    fn workspace_files_are_relative_sorted_and_skip_generated_trees() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            ".git",
            "target",
            "src/node_modules",
            ".venv",
            "__pycache__",
            "dist",
            "build",
            "src",
        ] {
            let path = dir.path().join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("file"), "").unwrap();
        }
        fs::write(dir.path().join("README.md"), "").unwrap();
        fs::write(dir.path().join("src/.git"), "").unwrap();
        #[cfg(unix)]
        {
            fs::write(dir.path().join("src/bad\nname"), "").unwrap();
            let path = dir.path().join("bad\x1bdir");
            fs::create_dir(&path).unwrap();
            fs::write(path.join("file"), "").unwrap();
        }
        assert_eq!(workspace_files(dir.path()), ["README.md", "src/file"]);
    }

    #[tokio::test]
    async fn terminal_host_lists_local_routes_and_reopens_saved_context() {
        let dir = tempfile::tempdir().unwrap();
        let route = Route {
            provider: "desktop".into(),
            model: "local-model".into(),
            wire: WireFormat::ChatCompletions,
            endpoint: "http://127.0.0.1:8000/v1".into(),
            api_key_env: None,
            chat_token_field: None,
            context_window: Some(262_144),
            pricing: None,
        };
        let alt = Route {
            provider: "desktop".into(),
            model: "alt-model".into(),
            wire: WireFormat::ChatCompletions,
            endpoint: "http://127.0.0.1:8001/v1".into(),
            api_key_env: None,
            chat_token_field: None,
            context_window: Some(128_000),
            pricing: None,
        };
        let cli =
            Cli::try_parse_from(["ion", "--no-tools", "--no-instructions", "--no-skills"]).unwrap();
        let mut setup = Setup {
            home: IonHome::new(dir.path().join("ion")),
            client: Arc::new(ScriptedProvider::new([Response {
                parts: vec![ContentPart::Text("done".into())],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            }])),
            model: model_ref(route.clone()),
            cfg: Arc::new(Config {
                active: Some(route.clone()),
                routes: vec![route.clone(), alt.clone()],
                ui: UiSettings {
                    group_tools: false,
                    inline_diffs: true,
                },
                ..Config::default()
            }),
            opts: Options::from(&cli),
            env: ChildEnv::default(),
            mcp_cfg: McpConfig::default(),
        };
        let resolver = setup.resolver();
        setup
            .opts
            .prepare(&setup.cfg.compaction, route.context_window, resolver)
            .unwrap();
        let host = Host::new(&setup, None, false);
        assert_eq!(host.model_meta(&setup.model).context_window, Some(262_144));
        let rows = host.models();
        assert_eq!(
            rows.iter()
                .map(|r| (r.id.as_str(), r.available))
                .collect::<Vec<_>>(),
            [("desktop/local-model", true), ("desktop/alt-model", true)]
        );
        assert_eq!(
            host.tool_display(),
            ToolDisplay {
                grouped: false,
                inline_diffs: true
            }
        );
        host.model("desktop/alt-model").unwrap();
        let display = ToolDisplay {
            grouped: true,
            inline_diffs: false,
        };
        host.save_tool_display(display).unwrap();
        assert_eq!(Host::new(&setup, None, false).tool_display(), display);
        let cfg = setup.home.load().unwrap();
        assert_eq!(
            cfg.ui,
            UiSettings {
                group_tools: true,
                inline_diffs: false
            }
        );
        assert_eq!(cfg.active.as_ref().map(|r| &r.model), Some(&alt.model));
        setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                if let Some(r) = &mut cfg.active {
                    r.context_window = Some(150_000);
                    r.pricing = Some(ion_coding::config::Pricing {
                        input: 0.0,
                        output: 0.0,
                        cache_read: 0.0,
                        cache_write: 0.0,
                    });
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            host.model_meta(&model_ref(alt)),
            ModelMeta {
                context_window: Some(150_000),
                pricing: Some(ModelPricing::default())
            }
        );

        let source = setup
            .open_at(Some(dir.path().into()), false, None, false, None)
            .await
            .unwrap();
        let settings = source.settings().await.unwrap();
        assert_eq!(settings.context_window, Some(262_144));
        assert!(settings.auto_compact);
        source.set_effort(Some(Effort::High)).await.unwrap();
        source.prompt("Remember the working context").await.unwrap();
        let rows = host.sessions().await.unwrap();
        let [row] = rows.as_slice() else {
            panic!("expected one recent session")
        };
        assert!(row.label.contains("just now"));
        assert!(row.label.contains("Remember the working context"));

        let fresh = host.open(&source, None).await.unwrap();
        assert_ne!(source.id(), fresh.id());
        assert!(fresh.page(Seq(0), 1).await.unwrap().is_empty());
        assert_eq!(fresh.settings().await.unwrap().effort, Some(Effort::High));
        let id = source.id().clone();
        source.close().await.unwrap();

        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("other.txt"), "").unwrap();
        let current = setup
            .open_at(Some(other.clone()), true, None, false, None)
            .await
            .unwrap();
        let reopened = host.open(&current, Some(&row.id)).await.unwrap();
        assert_eq!(reopened.id(), &id);
        let old = dir.path().canonicalize().unwrap();
        let cwd = other.canonicalize().unwrap();
        let settings = reopened.settings().await.unwrap();
        assert_eq!(settings.cwd, cwd);
        assert_eq!(settings.context_window, Some(262_144));
        assert_eq!(host.discover_files(settings.cwd).await, ["other.txt"]);
        assert_eq!(
            host.workspace_notice(&reopened).await.unwrap(),
            Some(format!(
                "Session last used {}; active workspace is {}",
                old.display(),
                cwd.display()
            ))
        );
        current.close().await.unwrap();
        assert!(!reopened.page(Seq(0), 1).await.unwrap().is_empty());
        reopened.close().await.unwrap();
        fresh.close().await.unwrap();
    }
}
