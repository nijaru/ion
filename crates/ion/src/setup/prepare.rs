//! Resolve a selected connection against the configuration the session will use.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ion_agent::{ExecutionBackend, ModelProvider};
use ion_ai::{Effort, ModelRef};
use ion_harness::{
    ChildEnv, SearchModels, SearchTarget,
    config::{AcpProvider, Config, IonHome, Route},
    mcp::McpConfig,
    resources::credential_names,
    routes::{ModelBinding, check_effort, resolve_effort},
};
use ion_ui::{ModelMeta, ModelPricing};

use super::{Options, Setup, input, peer, reopen::route_id, startup::Mode};
use crate::Result;

pub(super) struct Selection {
    pub model: ModelRef,
    pub source: Source,
    search: Option<SearchTarget>,
    pub effort: Option<Effort>,
    pub notice: Option<String>,
}

pub(super) enum Source {
    Native(Arc<dyn ModelProvider>, Option<Route>),
    Agent(AcpProvider),
}

#[derive(Clone, Copy)]
pub(super) enum Request {
    Launch(Mode),
    Reopen {
        inherited: Option<Effort>,
    },
    Select {
        effort: Option<Option<Effort>>,
        fast: bool,
    },
    Reload {
        effort: Option<Effort>,
        model_available: bool,
    },
}

pub(super) struct Resolved {
    request: Request,
    home: IonHome,
    opts: Options,
    pub cfg: Config,
    pub backend: ExecutionBackend,
    pub search: SearchModels,
    pub model: ModelRef,
    pub meta: ModelMeta,
    pub effort: Option<Effort>,
    env: ChildEnv,
}

impl Selection {
    pub(super) fn native(
        binding: ModelBinding,
        route: Option<Route>,
        effort: Option<Effort>,
        notice: Option<String>,
    ) -> Self {
        let (client, model) = binding.client;
        Self {
            model,
            search: binding
                .search
                .or_else(|| route.as_ref().and_then(SearchTarget::unavailable)),
            source: Source::Native(client, route),
            effort,
            notice,
        }
    }

    pub(super) fn agent(peer: AcpProvider, model: ModelRef, effort: Option<Effort>) -> Self {
        Self {
            model,
            source: Source::Agent(peer),
            search: None,
            effort,
            notice: None,
        }
    }

    pub(super) fn route(&self) -> Option<&Route> {
        match &self.source {
            Source::Native(_, route) => route.as_ref(),
            Source::Agent(_) => None,
        }
    }

    pub(super) fn inferred(&self, cfg: &Config) -> Option<&Route> {
        self.route()
            .filter(|r| cfg.bound_route(&r.provider, &r.model).is_none())
    }

    pub(super) fn prepare(
        &self,
        home: IonHome,
        opts: Options,
        mut cfg: Config,
        mut env: ChildEnv,
        request: Request,
    ) -> Result<Resolved> {
        // The summarizer and delegated tools must see even an inferred or
        // discovered connection. Persistence is a separate, later decision.
        let route = self.route();
        if let Some(route) = route {
            cfg.update_route(route.clone());
        }
        // Bind model and search exclusions before any peer or tool can launch.
        env.deny(credential_names(&cfg, None));
        let (backend, mut meta) = match &self.source {
            Source::Native(client, _) => (
                ExecutionBackend::Model(client.clone()),
                opts.meta(&cfg, route),
            ),
            Source::Agent(agent) => {
                let backend = peer::backend(&opts, agent, &env)?;
                let catalog = opts.live.catalog(&home, agent);
                let meta = peer::meta(&cfg, &route_id(&self.model), catalog.as_deref());
                (backend, meta)
            }
        };
        let effort = if let Request::Select {
            effort: Some(None),
            fast,
        } = request
        {
            // An explicit provider default must survive a saved preference.
            meta.fast = fast;
            None
        } else if let Request::Reload {
            effort,
            model_available,
        } = request
        {
            // None is an active choice on reload, not a request for the new default.
            check_effort(route, effort)
                .map_err(|err| input(format!("{err}; choose /thinking first")))?;
            if model_available && backend.provider().is_some_and(|p| !p.available()) {
                return Err(
                    input("Current model is unavailable; run /login or choose /model").into(),
                );
            }
            effort
        } else {
            let explicit = if let Request::Select { effort, fast } = request {
                meta.fast = fast;
                effort.flatten()
            } else {
                opts.tuning.thinking.map(crate::args::Thinking::effort)
            };
            let inherited = match request {
                Request::Reopen { inherited } => inherited,
                _ => None,
            };
            let level = resolve_effort(explicit, self.effort, route, inherited)?;
            // Try explicit levels live, but never assume a saved preference
            // works for a model whose capabilities are unknown or have changed.
            match self.source {
                Source::Agent(_) => level.or(meta.effective_default()),
                Source::Native(..) => level,
            }
        };
        Ok(Resolved {
            search: match self.source {
                Source::Agent(_) => SearchModels::Peer,
                Source::Native(..) => SearchModels::new(&home, &cfg, self.search.clone()),
            },
            request,
            home,
            opts,
            cfg,
            env,
            backend,
            model: self.model.clone(),
            meta,
            effort,
        })
    }
}

impl Options {
    pub(super) fn meta(&self, cfg: &Config, route: Option<&Route>) -> ModelMeta {
        ModelMeta {
            context_window: self
                .tuning
                .context_window
                .or_else(|| route.and_then(Route::effective_context_window))
                .or(cfg.compaction.context_window),
            default_effort: route.and_then(|r| r.default_effort),
            efforts: route.map(Route::efforts),
            default_fast: route.filter(|r| r.supports_priority()).map(|r| r.fast),
            fast: route.is_some_and(Route::default_fast),
            pricing: route
                .and_then(Route::effective_pricing)
                .map(|p| ModelPricing {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                    cache_write: p.cache_write,
                }),
        }
    }
}

impl Resolved {
    pub(super) fn owner(&self) -> Option<&str> {
        match &self.backend {
            ExecutionBackend::Agent(peer) => Some(peer.peer_id()),
            ExecutionBackend::Model(_) => None,
        }
    }

    // A model switch changes only the live context window. New sessions and
    // full reloads also bind the summarizer against the accepted configuration.
    pub(super) fn session(
        mut self,
        mcp_cfg: McpConfig,
        worktrees: Arc<Mutex<Vec<PathBuf>>>,
    ) -> Result<Setup> {
        // Reopening inherits prompt text. Never interpret it as a filename twice.
        if matches!(self.request, Request::Launch(_) | Request::Reload { .. }) {
            self.opts.prepare_prompts()?;
        }
        self.opts.effort = self.effort;
        let mut setup = Setup {
            home: self.home,
            opts: self.opts,
            mcp_cfg,
            worktrees,
            cfg: Arc::new(self.cfg),
            env: self.env,
            backend: self.backend,
            search: self.search,
            model: self.model,
            temporary_model: false,
        };
        let routes = match self.request {
            Request::Launch(Mode::SettleOperator) => None,
            Request::Launch(Mode::Headless) => {
                setup.backend.provider().map(|_| setup.routes(false))
            }
            Request::Reload {
                model_available, ..
            } => Some(setup.routes(!model_available)),
            // A terminal can switch to native execution in the same actor.
            _ => Some(setup.routes(true)),
        };
        setup
            .opts
            .prepare_compaction(&setup.cfg.compaction, self.meta.context_window, routes)?;
        Ok(setup)
    }
}
