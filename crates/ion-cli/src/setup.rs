mod discover;
mod profile;
mod reopen;
mod startup;
use reopen::Target;
mod terminal;
pub(crate) use reopen::resolve_arg as resolve_session_arg;
pub use terminal::Host;

use std::{
    cell::RefCell,
    env, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use ion_coding::{
    ChildEnv, RouteResolver,
    auth::{AuthStore, CodexProvider, OAuthEndpoints, codex_endpoint_override},
    config::{Config, ConfigError, IonHome, PROVIDERS, Provider, Route},
    mcp::{McpConfig, McpManager},
    resources::{ToolScope, credential_names, manager},
    worktree::Worktree,
};
use ion_proto::acp::SessionFactory;
use ion_runtime::{HttpProvider, ModelProvider, RuntimeError, Session};
use ion_tui::unavailable_route;
use ion_wire::{Effort, ModelId, ModelRef, ProviderId, http::WireFormat};
use uuid::Uuid;

use crate::{
    Result,
    args::{Cli, RouteArgs},
    setup::profile::Options,
};

#[derive(Clone)]
pub struct Setup {
    home: IonHome,
    client: Arc<dyn ModelProvider>,
    model: ModelRef,
    cfg: Arc<Config>,
    opts: Options,
    env: ChildEnv,
    mcp_cfg: McpConfig,
    worktrees: Arc<Mutex<Vec<PathBuf>>>,
}

pub struct Launch {
    pub setup: Setup,
    pub cli: Cli,
    pub open: Open,
    pub notice: Option<String>,
    pub hold_prompt: bool,
}

pub struct Open {
    cwd: Option<PathBuf>,
    target: Target,
}

impl Launch {
    pub async fn prepare(cli: Cli, interactive: bool) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let home = IonHome::resolve()?;
            let (cwd, target, notice) = if cli.continue_session {
                let (cwd, target, notice) =
                    Target::recent(&home, workspace(cli.cwd.clone())?, interactive)?;
                (Some(cwd), target, notice)
            } else {
                let target = match cli.session.clone() {
                    Some(path) => Target::named(&home, path, cli.recover_turn)?,
                    None if cli.resume => Target::Picker,
                    None if cli.no_session => Target::Memory,
                    None => Target::New(None),
                };
                (cli.cwd.clone(), target, None)
            };
            let saved = target.saved();
            if cli.worktree && saved.is_some() {
                return Err(input(
                    "--worktree requires a new session; the selected journal already exists",
                )
                .into());
            }
            let mode = if interactive {
                startup::Mode::Terminal
            } else if cli.recover_turn && saved.is_some_and(|s| s.cut == reopen::Cut::Operator) {
                startup::Mode::SettleOperator
            } else {
                startup::Mode::Headless
            };
            let (setup, route_notice) = Setup::load(home, &cli, mode, saved)?;
            let hold_prompt = route_notice.is_some();
            let notice = match (notice, route_notice) {
                (Some(a), Some(b)) => Some(format!("{a} · {b}")),
                (Some(a), None) => Some(a.to_owned()),
                (None, b) => b,
            };
            Ok(Self {
                setup,
                cli,
                open: Open { cwd, target },
                notice,
                hold_prompt,
            })
        })
        .await?
    }
}

impl Setup {
    fn load(
        home: IonHome,
        cli: &Cli,
        mode: startup::Mode,
        saved: Option<&reopen::Saved>,
    ) -> Result<(Self, Option<String>)> {
        let mut opts = Options::from(cli);
        let cfg = home.load()?;
        let binding = saved.and_then(|s| s.model.as_ref());
        let startup::Selection {
            route,
            provider: (client, model),
            notice,
        } = startup::resolve(&home, &cfg, cli.model.as_deref(), binding, mode)?;
        let route = route.as_ref();
        let route_window = route.and_then(Route::effective_context_window);
        if opts.tuning.thinking.is_none() {
            opts.effort = route.and_then(Route::supported_default_effort);
        }
        check_effort(route, opts.effort)?;
        let mut env = ChildEnv::default();
        env.deny(credential_names(&cfg, route));
        let mcp_cfg = if opts.read_only || opts.tuning.no_tools {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        let mut setup = Self {
            home,
            client,
            model,
            cfg: Arc::new(cfg),
            opts,
            env,
            mcp_cfg,
            worktrees: Default::default(),
        };
        setup.opts.prepare(
            &setup.cfg.compaction,
            route_window,
            setup.resolver(mode != startup::Mode::Headless),
        )?;
        Ok((setup, notice))
    }

    pub fn needs_login(&self) -> bool {
        !self.client.available()
    }

    pub fn fullscreen(&self) -> bool {
        self.cfg.ui.fullscreen
    }

    fn tool_scope(&self) -> ToolScope {
        ToolScope::new(self.cfg.clone(), self.env.clone(), self.mcp_cfg.clone())
    }

    pub async fn close_with(
        &self,
        run: impl AsyncFnOnce(&RefCell<ToolScope>) -> Result<u8>,
    ) -> Result<u8> {
        let scope = RefCell::new(self.tool_scope());
        let out = run(&scope).await;
        // Retire execution resources before relinquishing the worktree handle.
        let mcp_err = match scope.into_inner().current().mcp() {
            Some(mcp) => mcp.close().await.err(),
            None => None,
        };
        for path in self.leave_worktrees() {
            crate::diagnostic(format_args!("worktree kept: {}", path.display()));
        }
        match (out, mcp_err) {
            (Ok(0), Some(err)) => Err(err.into()),
            (Ok(code), Some(err)) => {
                crate::diagnostic(err);
                Ok(code)
            }
            (Err(run), Some(err)) => Err(io::Error::other(format!("{run}\n{err}")).into()),
            (out, None) => out,
        }
    }

    pub async fn open(&self, open: Open, mcp: Option<&Arc<McpManager>>) -> Result<Session> {
        let setup = self.clone();
        let mcp = mcp.cloned();
        let (rt, target, worktree) = tokio::task::spawn_blocking(move || -> Result<_> {
            let Open { cwd, target } = open;
            let cwd = match (cwd, target.saved()) {
                (None, Some(saved)) => saved.recorded_cwd()?,
                (cwd, _) => cwd,
            };
            let cwd = workspace(cwd)?;
            if matches!(target, Target::New(None)) {
                ion_core::sqlite::create_private_dir_all(&setup.home.sessions())?;
            }
            let managed = matches!(target, Target::New(_) | Target::Memory)
                && (setup.opts.worktree.enabled || setup.cfg.worktree.enabled);
            if !managed {
                return Ok((setup.runtime(cwd, mcp.as_ref())?, target, None));
            }
            if let Target::New(Some(path)) = &target {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    workspace(Some(parent.to_owned()))?;
                }
                match path.symlink_metadata() {
                    Ok(_) => {
                        return Err(
                            input(format!("Session already exists: {}", path.display())).into()
                        );
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            let tools = setup.tools(mcp.as_ref())?;
            let path = setup.enter_worktree(cwd)?;
            let rt = setup
                .runtime_with_tools(path.clone(), mcp.as_ref(), tools)
                .map_err(|err| kept_worktree(err, &path))?;
            Ok((rt, target, Some(path)))
        })
        .await??;
        let opened = |err: RuntimeError| -> Box<dyn std::error::Error + Send + Sync> {
            match &worktree {
                Some(path) => kept_worktree(err, path).into(),
                None => err.into(),
            }
        };
        let forking = matches!(target, Target::Fork(..));
        let (path, saved) = match target {
            Target::Picker | Target::Memory => return rt.open_memory().await.map_err(opened),
            Target::New(path) => {
                let path = path
                    .unwrap_or_else(|| self.home.sessions().join(format!("{}.db", Uuid::now_v7())));
                return rt.open_new(&path).await.map_err(|err| {
                    let err = opened(err);
                    io::Error::other(format!("{err}; journal destination: {}", path.display()))
                        .into()
                });
            }
            Target::Existing(path, saved) => (path, saved),
            Target::Fork(src, cut, saved) => {
                let dir = self.home.sessions();
                let id = saved.at.0.clone();
                let path =
                    tokio::task::spawn_blocking(move || reopen::fork_journal(&src, &dir, id, &cut))
                        .await??;
                (path, saved)
            }
        };
        let out = Self::open_saved(rt, &path, saved).await;
        if forking {
            out.map_err(|err| {
                io::Error::other(format!("{err}; fork kept: {}", path.display())).into()
            })
        } else {
            out
        }
    }

    async fn open_saved(
        rt: ion_runtime::Runtime,
        path: &Path,
        saved: reopen::Saved,
    ) -> Result<Session> {
        // The path may now name a divergent copy; compare the leased journal itself.
        let session = rt.open_existing(path).await?;
        let check = session
            .reopen_state()
            .await
            .map(|s| reopen::Saved::from(s) == saved);
        let err = match check {
            Ok(true) => return Ok(session),
            Ok(false) => {
                input("Session changed while opening; reopen to use the current session").into()
            }
            Err(err) => err.into(),
        };
        let closed = session
            .close()
            .await
            .map_err(Into::into)
            .and_then(crate::cleanup);
        crate::with_cleanup(Err(err), closed)
    }

    async fn workspace_notice(session: &Session) -> Result<Option<String>> {
        let Some(binding) = session.history_binding() else {
            return Ok(None);
        };
        let cwd = session.settings().await?.cwd;
        tokio::task::spawn_blocking(move || {
            let hdr = binding.open()?.header()?;
            let notice = match hdr.workspace {
                Some(old) if Path::new(&old) != cwd => Some(format!(
                    "Session last used {old}; active workspace is {}",
                    cwd.display()
                )),
                None if hdr.rev > ion_core::Seq(0) => Some(format!(
                    "Session workspace was not recorded; active workspace is {}",
                    cwd.display()
                )),
                _ => None,
            };
            Ok(notice)
        })
        .await?
    }

    pub async fn acp(&self, cli: &Cli) -> Result<SessionFactory> {
        if self.opts.worktree.enabled || self.cfg.worktree.enabled {
            return Err(input("ACP uses the client workspace; disable worktree.enabled in config.json to start ACP").into());
        }
        let cwd = cli.cwd.clone();
        let limit =
            tokio::task::spawn_blocking(move || cwd.as_deref().map(Path::canonicalize).transpose())
                .await??;
        let dir = (!cli.no_session).then(|| self.home.sessions());
        let setup = self.clone();
        Ok(SessionFactory::with_runtime_cleanup(dir, move |cwd| {
            if limit.as_ref().is_some_and(|path| path != &cwd) {
                return Err(input("ACP session cwd must match --cwd").into());
            }
            let mcp = setup.mcp();
            let runtime = setup.runtime(cwd, mcp.as_ref())?;
            Ok((runtime, move || async move {
                if let Some(mcp) = mcp {
                    mcp.close().await.map_err(RuntimeError::from)?;
                }
                Ok(())
            }))
        }))
    }

    /// Bind a fresh session to a managed worktree; reopened sessions stay put.
    fn enter_worktree(&self, cwd: PathBuf) -> Result<PathBuf> {
        let request = &self.opts.worktree;
        let config = &self.cfg.worktree;
        let parent = request
            .dir
            .as_ref()
            .or(config.dir.as_ref())
            .cloned()
            .unwrap_or_else(|| self.home.path().join("worktrees"));
        let wt = Worktree::create(&cwd, &parent)?;
        let path = wt.path().to_owned();
        self.worktrees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.clone());
        Ok(path)
    }

    fn leave_worktrees(&self) -> Vec<PathBuf> {
        // Saved sessions may still refer to these workspaces. Reclamation
        // requires a separate, explicit lifecycle operation.
        std::mem::take(
            &mut *self
                .worktrees
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn mcp(&self) -> Option<Arc<McpManager>> {
        manager(&self.mcp_cfg, &self.env)
    }

    fn resolver(&self, allow_unavailable: bool) -> RouteResolver {
        let window = self.opts.tuning.context_window;
        let (home, cfg) = (self.home.clone(), self.cfg.clone());
        Arc::new(move |spec| {
            // Background requests must never fall through to a different provider's raw ID.
            let (provider, model) = spec
                .split_once('/')
                .filter(|(p, m)| !p.is_empty() && !m.is_empty())
                .ok_or("model route must be PROVIDER/MODEL")?;
            let result = qualified_route(&cfg, provider, model).and_then(|route| {
                Ok(ion_runtime::ResolvedModel {
                    provider: build_provider(&home, &route)?,
                    model: model_ref(&route),
                    effort: route.supported_default_effort(),
                    context_window: profile::context_window(
                        window,
                        route.effective_context_window(),
                        &cfg.compaction,
                    ),
                })
            });
            match result {
                Ok(route) => Ok(route),
                Err(_) if allow_unavailable => {
                    let (client, model) = unavailable_route(Some(ModelRef {
                        provider: ProviderId(provider.into()),
                        model: ModelId(model.into()),
                    }));
                    Ok(ion_runtime::ResolvedModel::new(client, model))
                }
                Err(err) => Err(err.to_string()),
            }
        })
    }
}

pub(crate) fn build_provider(home: &IonHome, route: &Route) -> Result<Arc<dyn ModelProvider>> {
    let mut ep = home.resolve_endpoint(route)?;
    if ep.wire == WireFormat::CodexResponses {
        if let Some(url) = codex_endpoint_override()? {
            ep.base_url = url;
        }
        return Ok(Arc::new(CodexProvider::new(
            AuthStore::new(home.clone()),
            OAuthEndpoints::from_env()?,
            ep,
        )?));
    }
    Ok(Arc::new(HttpProvider::new(ep)?))
}

fn kept_worktree(err: impl std::fmt::Display, path: &Path) -> io::Error {
    io::Error::other(format!("{err}; worktree kept: {}", path.display()))
}

pub(crate) fn workspace(cwd: Option<PathBuf>) -> io::Result<PathBuf> {
    let cwd = match cwd {
        Some(path) => path.canonicalize()?,
        None => env::current_dir()?.canonicalize()?,
    };
    if !cwd.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "cwd is not a directory",
        ));
    }
    Ok(cwd)
}

fn check_effort(route: Option<&Route>, effort: Option<Effort>) -> io::Result<()> {
    if let Some((route, level)) = route.zip(effort)
        && !route.supported_efforts().contains(&level)
    {
        return Err(input(format!(
            "Thinking level {} is unsupported by this model",
            level.label()
        )));
    }
    Ok(())
}

fn model_ref(route: &Route) -> ModelRef {
    ModelRef {
        provider: ProviderId(route.provider.clone()),
        model: ModelId(route.model.clone()),
    }
}

pub fn set_route(home: &IonHome, args: RouteArgs, context_window: Option<u64>) -> Result<Route> {
    home.update_config(|cfg| {
        let mut route = match cfg.route(&args.provider, &args.model).cloned() {
            Some(route) => route,
            None => match Provider::find(&args.provider) {
                Some(p) => p.route(args.model),
                None => Route {
                    provider: args.provider,
                    model: args.model,
                    wire: args
                        .wire
                        .ok_or_else(|| input("custom routes require --wire"))?
                        .into(),
                    endpoint: args
                        .endpoint
                        .clone()
                        .ok_or_else(|| input("custom routes require --endpoint"))?,
                    api_key_env: None,
                    chat_token_field: None,
                    context_window: None,
                    pricing: None,
                    default_effort: None,
                },
            },
        };
        if let Some(wire) = args.wire {
            let wire = wire.into();
            if route.wire != wire {
                route.chat_token_field = None;
            }
            route.wire = wire;
        }
        if let Some(url) = args.endpoint
            && route.endpoint != url
        {
            route.endpoint = url;
            route.api_key_env = None;
        }
        if args.api_key_env.is_some() {
            route.api_key_env = args.api_key_env;
        }
        if args.chat_token_field.is_some() {
            route.chat_token_field = args.chat_token_field;
        }
        if context_window.is_some() {
            route.context_window = context_window;
        }
        cfg.select_route(route.clone());
        Ok(route)
    })
}

fn qualified_route(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    if provider.is_empty() || model.is_empty() {
        return Err(input("model route must be PROVIDER/MODEL").into());
    }
    cfg.route(provider, model)
        .cloned()
        .or_else(|| Provider::find(provider).map(|p| p.route(model)))
        .ok_or_else(|| {
            input(format!(
                "unknown route {provider}/{model}; configure it with ion use"
            ))
            .into()
        })
}

fn known_provider<'a>(provider: &str, ids: impl Iterator<Item = &'a str>) -> bool {
    ids.chain(PROVIDERS.iter().map(|p| p.id))
        .any(|id| id.eq_ignore_ascii_case(provider))
}

pub(crate) fn select(cfg: &Config, model: Option<&str>) -> Result<Route> {
    let Some(spec) = model else {
        return Ok(cfg.active.clone().ok_or(ConfigError::NoRoute)?);
    };
    if let Some((provider, model)) = spec.split_once('/') {
        if provider.is_empty() || model.is_empty() {
            return Err(input("--model must be PROVIDER/MODEL or a model ID").into());
        }
        let mut qualified = Vec::new();
        for route in cfg.catalog() {
            if route.provider == provider && route.model == model {
                return Ok(route);
            }
            if route.provider.eq_ignore_ascii_case(provider)
                && route.model.eq_ignore_ascii_case(model)
            {
                qualified.push(route);
            }
        }
        if !qualified.is_empty() {
            return unique_model(spec, qualified);
        }
        // A known provider prefix is an explicit route, not a fuzzy model search.
        if known_provider(provider, cfg.routes().map(|r| r.provider.as_str())) {
            return qualified_route(cfg, provider, model);
        }
    }

    let query = spec.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    for route in cfg.catalog() {
        let model = route.model.to_ascii_lowercase();
        if model == query {
            exact.push(route);
        } else if !spec.contains('/') && !query.is_empty() && model.contains(&query) {
            partial.push(route);
        }
    }
    unique_model(spec, if exact.is_empty() { partial } else { exact })
}

fn unique_model(spec: &str, mut matches: Vec<Route>) -> Result<Route> {
    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    let mut ids: Vec<_> = matches
        .iter()
        .map(|r| format!("{}/{}", r.provider, r.model))
        .collect();
    ids.sort();
    Err(input(if ids.is_empty() && spec.contains('/') {
        format!("unknown route {spec}; configure it with ion use")
    } else if ids.is_empty() {
        format!("unknown model {spec}; run ion models or ion use")
    } else {
        format!("ambiguous model {spec}; choose {}", ids.join(", "))
    })
    .into())
}

pub fn input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[cfg(all(test, unix))]
mod acp_tests;
