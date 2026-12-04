use std::{
    env, io,
    path::{Path, PathBuf},
};

use ion_coding::{
    config::{Config, ConfigError, IonHome, Provider, Route},
    instructions,
};
use ion_proto::acp::SessionFactory;
use ion_runtime::{HttpProvider, Runtime, RuntimeError, RuntimeProfile, Session};
use ion_wire::{ModelId, ModelRef, ProviderId, http::HttpClient};
use uuid::Uuid;

use crate::{
    Result,
    args::{Cli, RouteArgs},
};

pub struct Setup {
    home: IonHome,
    client: HttpClient,
    model: ModelRef,
    read_only: bool,
    no_instructions: bool,
    scrub_env: Vec<String>,
}

impl Setup {
    pub fn new(cli: &Cli) -> Result<Self> {
        let home = IonHome::resolve()?;
        let cfg = home.load()?;
        let route = select(&cfg, cli.model.as_deref())?;
        let client = HttpClient::new(home.resolve_endpoint(&route)?)?;
        let scrub_env = cfg
            .active
            .iter()
            .chain(&cfg.routes)
            .chain([&route])
            .filter_map(|r| r.api_key_env.clone())
            .collect();
        let model = ModelRef {
            provider: ProviderId(route.provider),
            model: ModelId(route.model),
        };
        Ok(Self {
            home,
            client,
            model,
            read_only: cli.read_only,
            no_instructions: cli.no_instructions,
            scrub_env,
        })
    }

    pub async fn open(&self, cli: &Cli) -> Result<Session> {
        let cwd = match &cli.cwd {
            Some(path) => path.canonicalize()?,
            None => env::current_dir()?,
        };
        if !cwd.metadata()?.is_dir() {
            return Err(
                io::Error::new(io::ErrorKind::NotADirectory, "cwd is not a directory").into(),
            );
        }
        let rt = self.runtime(cwd)?;
        if cli.no_session {
            return Ok(rt.open_memory().await?);
        }
        let path = match &cli.session {
            Some(path) => path.clone(),
            None => {
                let dir = self.home.sessions();
                ion_core::sqlite::create_private_dir_all(&dir)?;
                dir.join(format!("{}.db", Uuid::now_v7()))
            }
        };
        Ok(rt.open_or_create(path).await?)
    }

    pub fn acp(self, cli: &Cli) -> Result<SessionFactory> {
        let limit = cli.cwd.as_deref().map(Path::canonicalize).transpose()?;
        let dir = (!cli.no_session).then(|| self.home.sessions());
        Ok(SessionFactory::with_runtime(dir, move |cwd| {
            if limit.as_ref().is_some_and(|path| path != &cwd) {
                return Err(input("ACP session cwd must match --cwd").into());
            }
            Ok(self.runtime(cwd)?)
        }))
    }

    fn runtime(&self, cwd: PathBuf) -> std::result::Result<Runtime, RuntimeError> {
        let system = if self.no_instructions {
            Vec::new()
        } else {
            instructions::discover_with_home(&cwd, None, Some(self.home.path()))?
                .into_iter()
                .map(|doc| doc.text)
                .collect()
        };
        let tools = if self.read_only {
            ion_coding::read_only_tools(cwd.clone())
        } else {
            ion_coding::tools_with_scrub_env(cwd.clone(), self.scrub_env.clone())
        };
        let profile =
            RuntimeProfile::builder(HttpProvider::new(self.client.clone()), self.model.clone())
                .cwd(cwd)
                .system(system)
                .tools(tools)
                .build()?;
        Ok(Runtime::new(profile))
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
