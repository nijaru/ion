use std::{
    env, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_coding::{
    ChildEnv, RouteResolver, SubagentTool,
    code_mode::CodeExecTool,
    config::{Config, ConfigError, IonHome, Provider, Route},
    instructions,
    mcp::{McpConfig, McpManager},
};
use ion_proto::acp::SessionFactory;
use ion_runtime::{HttpProvider, ModelProvider, Runtime, RuntimeError, RuntimeProfile, Session};
use ion_wire::{ModelId, ModelRef, ProviderId};
use uuid::Uuid;

use crate::{
    Result,
    args::{Cli, RouteArgs},
};

#[derive(Clone)]
pub struct Setup {
    home: IonHome,
    client: Arc<dyn ModelProvider>,
    model: ModelRef,
    cfg: Arc<Config>,
    read_only: bool,
    code_mode: bool,
    no_instructions: bool,
    env: ChildEnv,
    mcp_cfg: McpConfig,
}

impl Setup {
    pub async fn new(cli: &Cli) -> Result<Self> {
        let (model, read_only, code_mode, no_instructions) = (
            cli.model.clone(),
            cli.read_only,
            cli.code_mode,
            cli.no_instructions,
        );
        tokio::task::spawn_blocking(move || {
            Self::load(model.as_deref(), read_only, code_mode, no_instructions)
        })
        .await?
    }

    fn load(
        model: Option<&str>,
        read_only: bool,
        code_mode: bool,
        no_instructions: bool,
    ) -> Result<Self> {
        let home = IonHome::resolve()?;
        let cfg = home.load()?;
        let route = select(&cfg, model)?;
        let client = HttpProvider::new(home.resolve_endpoint(&route)?)?;
        let scrub_env = cfg
            .active
            .iter()
            .chain(&cfg.routes)
            .chain([&route])
            .filter_map(|r| r.api_key_env.clone())
            .collect();
        let env = ChildEnv::new(Vec::new(), scrub_env);
        let mcp_cfg = if read_only {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        Ok(Self {
            home,
            client: Arc::new(client),
            model: model_ref(route),
            cfg: Arc::new(cfg),
            read_only,
            code_mode,
            no_instructions,
            env,
            mcp_cfg,
        })
    }

    pub async fn close_with(
        &self,
        run: impl AsyncFnOnce(Option<&Arc<McpManager>>) -> Result<()>,
    ) -> Result<()> {
        let mcp = self.mcp();
        let out = run(mcp.as_ref()).await;
        if let Some(mcp) = mcp
            && let Err(err) = mcp.close().await
        {
            return match out {
                Ok(()) => Err(err.into()),
                Err(run) => Err(io::Error::other(format!("{run}\n{err}")).into()),
            };
        }
        out
    }

    pub async fn open(&self, cli: &Cli, mcp: Option<&Arc<McpManager>>) -> Result<Session> {
        let setup = self.clone();
        let mcp_bg = mcp.cloned();
        let (cwd, no_session, path) = (cli.cwd.clone(), cli.no_session, cli.session.clone());
        let (rt, path) = tokio::task::spawn_blocking(move || {
            let cwd = match cwd {
                Some(path) => path.canonicalize()?,
                None => env::current_dir()?,
            };
            if !cwd.metadata()?.is_dir() {
                return Err(
                    io::Error::new(io::ErrorKind::NotADirectory, "cwd is not a directory").into(),
                );
            }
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

    fn runtime(
        &self,
        cwd: PathBuf,
        mcp: Option<&Arc<McpManager>>,
    ) -> std::result::Result<Runtime, RuntimeError> {
        let system = if self.no_instructions {
            Vec::new()
        } else {
            instructions::discover_with_home(&cwd, None, Some(self.home.path()))?
                .into_iter()
                .map(|doc| doc.text)
                .collect()
        };
        let mut tools = if self.read_only {
            ion_coding::read_only_tools()
        } else {
            let mut tools = ion_coding::base_tools_with_env(self.env.clone());
            tools.push(Arc::new(SubagentTool::with_resolver(self.resolver())));
            tools
        };
        if self.code_mode {
            tools.push(Arc::new(CodeExecTool::new(Default::default())));
        }
        if let Some(mcp) = mcp {
            tools = mcp.tools_with_discovery(tools);
        }
        let profile = RuntimeProfile::builder(self.client.clone(), self.model.clone())
            .cwd(cwd)
            .system(system)
            .tools(tools)
            .build()?;
        Ok(Runtime::new(profile))
    }

    fn resolver(&self) -> RouteResolver {
        let (home, cfg) = (self.home.clone(), self.cfg.clone());
        Arc::new(move |spec| {
            let route = select(&cfg, Some(spec)).map_err(|err| err.to_string())?;
            let endpoint = home
                .resolve_endpoint(&route)
                .map_err(|err| err.to_string())?;
            let client = HttpProvider::new(endpoint).map_err(|err| err.to_string())?;
            Ok((Arc::new(client), model_ref(route)))
        })
    }
}

fn model_ref(route: Route) -> ModelRef {
    ModelRef {
        provider: ProviderId(route.provider),
        model: ModelId(route.model),
    }
}

pub fn set_route(home: &IonHome, args: RouteArgs) -> Result<Route> {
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
