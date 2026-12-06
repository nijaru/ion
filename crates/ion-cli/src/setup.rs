mod discover;
mod profile;
mod startup;
mod terminal;
pub use terminal::Host;

use std::{
    env, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_coding::{
    ChildEnv, RouteResolver,
    auth::{AuthStore, CodexProvider, OAuthEndpoints, codex_endpoint_override},
    config::{Config, ConfigError, IonHome, Provider, Route},
    mcp::{McpConfig, McpManager},
};
use ion_proto::acp::SessionFactory;
use ion_runtime::{HttpProvider, ModelProvider, RuntimeError, Session, StreamFuture};
use ion_tui::UNCONFIGURED_PROVIDER;
use ion_wire::{ModelId, ModelRef, ProviderId, Request, WireError, http::WireFormat};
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
    notice: Option<String>,
}

impl Setup {
    pub async fn new(cli: &Cli, interactive: bool) -> Result<Self> {
        let model = cli.model.clone();
        let opts = Options::from(cli);
        tokio::task::spawn_blocking(move || Self::load(model.as_deref(), opts, interactive)).await?
    }

    fn load(model: Option<&str>, mut opts: Options, interactive: bool) -> Result<Self> {
        let home = IonHome::resolve()?;
        let cfg = home.load()?;
        let startup::Selection {
            route,
            client,
            notice,
        } = startup::resolve(&home, &cfg, model, interactive)?;
        let route_window = route.as_ref().and_then(Route::effective_context_window);
        opts.effort = opts
            .effort
            .or(route.as_ref().and_then(|r| r.default_effort));
        let scrub_env = cfg
            .active
            .iter()
            .chain(&cfg.routes)
            .chain(&route)
            .filter_map(|r| r.api_key_env.clone())
            .collect();
        let env = ChildEnv::new(Vec::new(), scrub_env);
        let mcp_cfg = if opts.read_only || opts.tuning.no_tools {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        let mut setup = Self {
            home,
            client,
            model: route.map_or_else(unconfigured_model, model_ref),
            cfg: Arc::new(cfg),
            opts,
            env,
            mcp_cfg,
            notice,
        };
        setup
            .opts
            .prepare(&setup.cfg.compaction, route_window, setup.resolver())?;
        Ok(setup)
    }

    pub fn needs_login(&self) -> bool {
        self.model.provider.0 == UNCONFIGURED_PROVIDER
    }

    pub fn startup_notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub async fn close_with(
        &self,
        run: impl AsyncFnOnce(Option<&Arc<McpManager>>) -> Result<u8>,
    ) -> Result<u8> {
        let mcp = self.mcp();
        let out = run(mcp.as_ref()).await;
        if let Some(mcp) = mcp
            && let Err(err) = mcp.close().await
        {
            return match out {
                Ok(0) => Err(err.into()),
                Ok(code) => {
                    eprintln!("ion: {err}");
                    Ok(code)
                }
                Err(run) => Err(io::Error::other(format!("{run}\n{err}")).into()),
            };
        }
        out
    }

    pub async fn open(&self, cli: &Cli, mcp: Option<&Arc<McpManager>>) -> Result<Session> {
        self.open_at(
            cli.cwd.clone(),
            cli.no_session,
            cli.session.clone(),
            cli.recover_turn,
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
        if !cli.continue_session {
            return Ok((self.open(cli, mcp).await?, None));
        }
        let cwd = cli.cwd.clone();
        let dir = self.home.sessions();
        let (cwd, path) = tokio::task::spawn_blocking(move || -> Result<_> {
            let cwd = workspace(cwd)?;
            let path = terminal::sessions::recent(&dir, Some(&cwd), 1)?
                .pop()
                .map(|row| dir.join(row.id));
            Ok((cwd, path))
        })
        .await??;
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
        let existing = path.is_some();
        let session = self.open_at(Some(cwd), false, path, existing, mcp).await?;
        Ok((session, notice))
    }

    async fn open_at(
        &self,
        cwd: Option<PathBuf>,
        no_session: bool,
        path: Option<PathBuf>,
        existing: bool,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<Session> {
        let setup = self.clone();
        let mcp_bg = mcp.cloned();
        let (rt, path) = tokio::task::spawn_blocking(move || {
            let cwd = workspace(cwd)?;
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
            Some(path) if existing => rt.open_existing(path).await?,
            Some(path) => rt.open_or_create(path).await?,
            None => rt.open_memory().await?,
        };
        if let Some(mcp) = mcp
            && let Some(auth) = session.passive_authority().await?
        {
            let names: Vec<_> = auth
                .tools()
                .iter()
                .filter(|tool| tool.name.starts_with("mcp__"))
                .map(|tool| tool.name.clone())
                .collect();
            if !names.is_empty()
                && let Err(err) = mcp.restore_tools(session.catalog(), &names).await
            {
                let _ = session
                    .close_with(ion_runtime::CloseMode::StopAndJoin)
                    .await;
                return Err(err.into());
            }
        }
        Ok(session)
    }

    async fn workspace_notice(session: &Session) -> Result<Option<String>> {
        let Some(path) = session.history_path().map(Path::to_path_buf) else {
            return Ok(None);
        };
        let cwd = session.settings().await?.cwd;
        tokio::task::spawn_blocking(move || {
            let history = ion_core::SqliteHistory::open(path)?;
            let notice = match history.last_workspace()? {
                Some(old) if Path::new(&old) != cwd => Some(format!(
                    "Session last used {old}; active workspace is {}",
                    cwd.display()
                )),
                None if history.rev()? > ion_core::Seq(0) => Some(format!(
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

    fn mcp(&self) -> Option<Arc<McpManager>> {
        (!self.mcp_cfg.is_empty())
            .then(|| Arc::new(McpManager::with_env(self.mcp_cfg.clone(), self.env.clone())))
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

struct UnconfiguredProvider;

impl ModelProvider for UnconfiguredProvider {
    fn execution_identity(&self) -> &str {
        "unconfigured"
    }

    fn stream(&self, _req: Request) -> StreamFuture<'_> {
        Box::pin(std::future::ready(Err(WireError::Auth(
            "No model configured; run /login and /model".into(),
        ))))
    }
}

fn unconfigured_model() -> ModelRef {
    ModelRef {
        provider: ProviderId(UNCONFIGURED_PROVIDER.into()),
        model: ModelId("no model".into()),
    }
}

fn build_provider(home: &IonHome, route: &Route) -> Result<Arc<dyn ModelProvider>> {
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

fn workspace(cwd: Option<PathBuf>) -> io::Result<PathBuf> {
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
        let mut route = match saved(cfg, &args.provider, &args.model).cloned() {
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
        if let Some(prev) = cfg
            .routes
            .iter_mut()
            .find(|r| same(r, &route.provider, &route.model))
        {
            *prev = route.clone();
        } else {
            cfg.routes.push(route.clone());
        }
        cfg.active = Some(route.clone());
        Ok(route)
    })
}

fn select(cfg: &Config, model: Option<&str>) -> Result<Route> {
    let Some(spec) = model else {
        return Ok(cfg.active.clone().ok_or(ConfigError::NoRoute)?);
    };
    let (provider, model) = spec
        .split_once('/')
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .ok_or_else(|| input("--model must be PROVIDER/MODEL"))?;
    if let Some(route) = saved(cfg, provider, model) {
        return Ok(route.clone());
    }
    if let Some(p) = Provider::find(provider) {
        return Ok(p.route(model));
    }
    Err(input(format!("unknown route {spec}; configure it with ion use")).into())
}

fn saved<'a>(cfg: &'a Config, provider: &str, model: &str) -> Option<&'a Route> {
    cfg.active
        .iter()
        .chain(&cfg.routes)
        .find(|r| same(r, provider, model))
}

fn same(route: &Route, provider: &str, model: &str) -> bool {
    route.provider == provider && route.model == model
}

pub fn input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[cfg(all(test, unix))]
mod acp_tests;
