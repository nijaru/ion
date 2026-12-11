mod discover;
mod profile;
mod reopen;
mod startup;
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
    worktree::Worktree,
};
use ion_proto::acp::SessionFactory;
use ion_runtime::{HttpProvider, ModelProvider, RuntimeError, Session};
use ion_tui::unavailable_route;
use ion_wire::{ModelId, ModelRef, ProviderId, http::WireFormat};
use uuid::Uuid;

use crate::{
    Result,
    args::{Cli, RouteArgs},
    setup::profile::Options,
};

pub struct ToolScope {
    env: ChildEnv,
    seen: ChildEnv,
    defaults: Vec<String>,
    mcp_cfg: McpConfig,
    mcp: Option<Arc<McpManager>>,
}

impl ToolScope {
    fn new(setup: &Setup) -> Self {
        Self {
            env: setup.env.clone(),
            seen: setup.env.clone(),
            defaults: setup.cfg.default_tools.clone(),
            mcp_cfg: setup.mcp_cfg.clone(),
            mcp: setup.mcp(),
        }
    }

    pub fn mcp(&self) -> Option<Arc<McpManager>> {
        self.mcp.clone()
    }
}

#[derive(Clone)]
pub struct Setup {
    home: IonHome,
    client: Arc<dyn ModelProvider>,
    model: ModelRef,
    cfg: Arc<Config>,
    opts: Options,
    env: ChildEnv,
    mcp_cfg: McpConfig,
    notice: Option<String>,
    continuation: Option<reopen::Continuation>,
    saved: Option<reopen::Saved>,
    session_path: Option<PathBuf>,
    wt: WorktreeOpts,
    worktree: WorktreeSlot,
}

#[derive(Clone, Default)]
pub(crate) struct WorktreeOpts {
    enabled: bool,
    dir: Option<PathBuf>,
}

/// Shared so the `open_at` clone records the worktree for `close_with`.
#[derive(Default)]
pub(crate) struct WorktreeSlot(Arc<Mutex<Vec<PathBuf>>>);

impl Clone for WorktreeSlot {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Setup {
    pub async fn new(cli: &Cli, interactive: bool) -> Result<Self> {
        let model = cli.model.clone();
        let opts = Options::from(cli);
        let wt = WorktreeOpts {
            enabled: cli.worktree,
            dir: cli.worktree_dir.clone(),
        };
        let cwd = cli.cwd.clone();
        let continuing = cli.continue_session;
        let recovering = cli.recover_turn;
        let session = (!continuing && !cli.no_session)
            .then(|| cli.session.clone())
            .flatten();
        tokio::task::spawn_blocking(move || {
            let home = IonHome::resolve()?;
            let continuation = continuing
                .then(|| reopen::Continuation::find(&home, cwd))
                .transpose()?;
            let resolved = session
                .as_deref()
                .map(|arg| resolve_session_arg(&home, arg))
                .transpose()?
                .flatten();
            let (session, expected) = match resolved {
                Some((path, id)) => (Some(path), Some(id)),
                None => (session, None),
            };
            let saved = match session.as_deref() {
                Some(path) if expected.is_some() || recovering || path.try_exists()? => {
                    Some(reopen::Saved::read(path)?)
                }
                _ => None,
            };
            if expected
                .as_ref()
                .is_some_and(|id| saved.as_ref().is_none_or(|saved| &saved.at.0 != id))
            {
                return Err(input("Session changed during ID lookup; retry").into());
            }
            let mode = if interactive {
                startup::Mode::Terminal
            } else if recovering
                && continuation
                    .as_ref()
                    .and_then(|c| c.saved.as_ref())
                    .or(saved.as_ref())
                    .is_some_and(|s| s.cut == reopen::Cut::Operator)
            {
                startup::Mode::SettleOperator
            } else {
                startup::Mode::Headless
            };
            let mut setup =
                Self::load(home, model.as_deref(), opts, mode, continuation, saved, wt)?;
            setup.session_path = session;
            Ok(setup)
        })
        .await?
    }

    fn load(
        home: IonHome,
        model: Option<&str>,
        mut opts: Options,
        mode: startup::Mode,
        continuation: Option<reopen::Continuation>,
        saved: Option<reopen::Saved>,
        wt: WorktreeOpts,
    ) -> Result<Self> {
        let cfg = home.load()?;
        let wt = WorktreeOpts {
            enabled: wt.enabled || cfg.worktree.enabled,
            dir: wt.dir.or_else(|| cfg.worktree.dir.clone()),
        };
        let binding = continuation
            .as_ref()
            .and_then(|c| c.saved.as_ref())
            .or(saved.as_ref())
            .and_then(|s| s.model.as_ref());
        let startup::Selection {
            selected,
            notice,
            unavailable,
        } = startup::resolve(&home, &cfg, model, binding, mode)?;
        let missing = unavailable
            .as_ref()
            .and_then(|m| qualified_route(&cfg, &m.provider.0, &m.model.0).ok());
        let route = selected.as_ref().map(|(r, _)| r).or(missing.as_ref());
        let route_window = route.and_then(Route::effective_context_window);
        if opts.tuning.thinking.is_none() {
            opts.effort = route.and_then(Route::supported_default_effort);
        }
        if let Some((route, level)) = route.zip(opts.effort)
            && !route.supported_efforts().contains(&level)
        {
            return Err(input(format!(
                "Thinking level {} is unsupported by this model",
                level.label()
            ))
            .into());
        }
        let mut env = ChildEnv::default();
        env.deny(credential_names(&cfg, route));
        let mcp_cfg = if opts.read_only || opts.tuning.no_tools {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        let (client, model) = selected.map_or_else(
            || unavailable_route(unavailable),
            |(r, p)| (p, model_ref(r)),
        );
        let mut setup = Self {
            home,
            client,
            model,
            cfg: Arc::new(cfg),
            opts,
            env,
            mcp_cfg,
            notice,
            continuation,
            saved,
            session_path: None,
            wt,
            worktree: WorktreeSlot::default(),
        };
        setup.opts.prepare(
            &setup.cfg.compaction,
            route_window,
            setup.summarizer(mode != startup::Mode::Headless),
        )?;
        Ok(setup)
    }

    pub fn needs_login(&self) -> bool {
        !self.client.available()
    }

    pub fn startup_notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn fullscreen(&self) -> bool {
        self.cfg.ui.fullscreen
    }

    pub async fn close_with(
        &self,
        run: impl AsyncFnOnce(&RefCell<ToolScope>) -> Result<u8>,
    ) -> Result<u8> {
        let scope = RefCell::new(ToolScope::new(self));
        let out = run(&scope).await;
        // Retire execution resources before relinquishing the worktree handle.
        let mcp_err = match scope.into_inner().mcp {
            Some(mcp) => mcp.close().await.err(),
            None => None,
        };
        for path in self.leave_worktrees() {
            eprintln!("ion: worktree kept: {}", path.display());
        }
        match (out, mcp_err) {
            (Ok(0), Some(err)) => Err(err.into()),
            (Ok(code), Some(err)) => {
                eprintln!("ion: {err}");
                Ok(code)
            }
            (Err(run), Some(err)) => Err(io::Error::other(format!("{run}\n{err}")).into()),
            (out, None) => out,
        }
    }

    pub async fn open(&self, cli: &Cli, mcp: Option<&Arc<McpManager>>) -> Result<Session> {
        let cwd = match &cli.cwd {
            Some(cwd) => Some(cwd.clone()),
            None => self
                .saved
                .as_ref()
                .map(|s| s.recorded_cwd())
                .transpose()?
                .flatten(),
        };
        self.open_at(
            cwd,
            cli.no_session,
            self.session_path.clone().or_else(|| cli.session.clone()),
            self.saved.as_ref(),
            mcp,
        )
        .await
    }

    pub async fn start(
        &self,
        cli: &Cli,
        headless: bool,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<(Session, Option<String>)> {
        let Some(reopen::Continuation { cwd, path, saved }) = &self.continuation else {
            return Ok((self.open(cli, mcp).await?, None));
        };
        let notice = if path.is_none() {
            if headless {
                return Err(input(format!(
                    "No previous session in this folder: {}",
                    cwd.display()
                ))
                .into());
            }
            Some("No previous session in this folder; started a new session".into())
        } else {
            None
        };
        let session = self
            .open_at(Some(cwd.clone()), false, path.clone(), saved.as_ref(), mcp)
            .await?;
        Ok((session, notice))
    }

    async fn open_at(
        &self,
        cwd: Option<PathBuf>,
        no_session: bool,
        path: Option<PathBuf>,
        saved: Option<&reopen::Saved>,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<Session> {
        let setup = self.clone();
        let mcp_bg = mcp.cloned();
        let fresh = saved.is_none();
        let (rt, path) = tokio::task::spawn_blocking(move || {
            let cwd = workspace(cwd)?;
            let cwd = setup.enter_worktree(cwd, fresh)?;
            let rt = setup.runtime(cwd, mcp_bg.as_ref())?;
            let path = match (no_session, path) {
                (true, _) => None,
                (false, Some(path)) => Some(path),
                (false, None) => {
                    let dir = setup.home.sessions();
                    ion_core::sqlite::create_private_dir_all(&dir)?;
                    Some(dir.join(format!("{}.db", Uuid::now_v7())))
                }
            };
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((rt, path))
        })
        .await??;
        let session = match path {
            Some(path) if saved.is_some() => rt.open_existing(path).await?,
            Some(path) => rt.open_or_create(path).await?,
            None => rt.open_memory().await?,
        };
        if session.history_path().is_some() {
            // The path may now name a divergent copy; compare the leased journal itself.
            let check = match saved {
                Some(saved) => session
                    .reopen_state()
                    .await
                    .map(|s| &reopen::Saved::from(s) == saved),
                None => session
                    .status()
                    .await
                    .map(|(rev, _)| rev == ion_core::Seq(0)),
            };
            if !matches!(check, Ok(true)) {
                session.close().await?;
                check?;
                return Err(input(
                    "Session changed while opening; reopen to use the current session",
                )
                .into());
            }
        }
        Ok(session)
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
    fn enter_worktree(&self, cwd: PathBuf, fresh: bool) -> Result<PathBuf> {
        if !fresh || !self.wt.enabled {
            return Ok(cwd);
        }
        let parent = self
            .wt
            .dir
            .clone()
            .unwrap_or_else(|| self.home.path().join("worktrees"));
        let mut slot = self
            .worktree
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let wt = Worktree::create(&cwd, &parent)?;
        let path = wt.path().to_owned();
        slot.push(path.clone());
        Ok(path)
    }

    fn leave_worktrees(&self) -> Vec<PathBuf> {
        // Saved sessions may still refer to these workspaces. Reclamation
        // requires a separate, explicit lifecycle operation.
        std::mem::take(
            &mut *self
                .worktree
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn mcp(&self) -> Option<Arc<McpManager>> {
        (!self.mcp_cfg.is_empty())
            .then(|| Arc::new(McpManager::with_env(self.mcp_cfg.clone(), self.env.clone())))
    }

    fn summarizer(&self, interactive: bool) -> RouteResolver {
        let resolve = self.resolver();
        Arc::new(move |spec| match resolve(spec) {
            Err(err) if interactive => {
                let (provider, model) = spec.split_once('/').ok_or(err)?;
                Ok(unavailable_route(Some(ModelRef {
                    provider: ProviderId(provider.into()),
                    model: ModelId(model.into()),
                })))
            }
            out => out,
        })
    }

    fn resolver(&self) -> RouteResolver {
        let (home, cfg) = (self.home.clone(), self.cfg.clone());
        Arc::new(move |spec| {
            let route = select(&cfg, Some(spec)).map_err(|err| err.to_string())?;
            let client = build_provider(&home, &route).map_err(|err| err.to_string())?;
            Ok((client, model_ref(route)))
        })
    }
}

fn credential_names<'a>(
    cfg: &'a Config,
    route: Option<&'a Route>,
) -> impl Iterator<Item = String> + 'a {
    cfg.active
        .iter()
        .chain(&cfg.routes)
        .chain(route)
        .filter_map(|r| r.api_key_env.clone())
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

fn model_ref(route: Route) -> ModelRef {
    ModelRef {
        provider: ProviderId(route.provider),
        model: ModelId(route.model),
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

pub(crate) fn select(cfg: &Config, model: Option<&str>) -> Result<Route> {
    let Some(spec) = model else {
        return Ok(cfg.active.clone().ok_or(ConfigError::NoRoute)?);
    };
    if let Some((provider, model)) = spec.split_once('/') {
        if provider.is_empty() || model.is_empty() {
            return Err(input("--model must be PROVIDER/MODEL or a model ID").into());
        }
        if let Some(route) = cfg.route(provider, model) {
            return Ok(route.clone());
        }
        let qualified: Vec<_> = cfg
            .catalog()
            .filter(|r| {
                r.provider.eq_ignore_ascii_case(provider) && r.model.eq_ignore_ascii_case(model)
            })
            .collect();
        if !qualified.is_empty() {
            return unique_model(spec, qualified);
        }
        // A known provider prefix is an explicit route, not a fuzzy model search.
        if PROVIDERS
            .iter()
            .any(|p| p.id.eq_ignore_ascii_case(provider))
            || cfg
                .routes()
                .any(|r| r.provider.eq_ignore_ascii_case(provider))
        {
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
