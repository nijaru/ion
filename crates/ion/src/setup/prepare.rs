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
    routes::{EffortChoice, ModelBinding, ModelMeta},
};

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
    Reopen,
    Branch(Option<Effort>),
    Select {
        effort: EffortChoice,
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
    search: Option<SearchTarget>,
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
        let choice = match request {
            Request::Launch(_) | Request::Reopen => EffortChoice::from_override(
                opts.tuning
                    .thinking
                    .map(crate::args::Thinking::effort)
                    .or(self.effort),
            ),
            Request::Select { effort, fast } => {
                meta.fast = fast;
                effort
            }
            Request::Branch(level) | Request::Reload { effort: level, .. } => {
                EffortChoice::Exact(level)
            }
        };
        let effort = meta.resolve_effort(&backend, choice).map_err(|err| {
            if matches!(request, Request::Reload { .. }) {
                input(format!("{err}; choose /thinking first"))
            } else {
                input(err)
            }
        })?;
        if matches!(
            request,
            Request::Reload {
                model_available: true,
                ..
            }
        ) && backend.provider().is_some_and(|p| !p.available())
        {
            return Err(input("Current model is unavailable; run /login or choose /model").into());
        }
        Ok(Resolved {
            search: self.search.clone(),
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
        let mut meta = ModelMeta::native(route);
        meta.context_window = self
            .tuning
            .context_window
            .or(meta.context_window)
            .or(cfg.compaction.context_window);
        meta
    }
}

impl Setup {
    /// A saved name locates configuration, but doesn't authorize transferring
    /// history to a replacement recipient. Only a fresh, qualified CLI choice
    /// can authorize that move; never reuse launch flags during navigation.
    pub(super) fn verify_resume(
        &self,
        saved: Option<&ion_session::sqlite::ReopenIdentity>,
        explicit: Option<&str>,
    ) -> Result<()> {
        let Some(saved) = saved else { return Ok(()) };
        let next = self.backend.destinations(&self.opts.compaction);
        if saved.model.is_none()
            // Offline history remains readable. Activation rechecks the saved
            // destination before installing a usable client.
            || (self.backend.provider().is_some_and(|p| !p.available()) && next.summary.is_none())
            || saved.destination.as_ref().is_some_and(|d| d.permits(&next))
            || (saved.cut != ion_session::sqlite::ReopenCut::Model
                && explicit == Some(route_id(&self.model).as_str()))
        {
            return Ok(());
        }
        Err(input(format!(
            "Saved destination changed or is unverified. Restore its configuration or start a new session. To share this history with the current destination, reopen with --session PATH --allow-destination-change --model {}",
            route_id(&self.model)
        )).into())
    }
}

impl Resolved {
    pub(super) fn search_models(&self, current: Option<&SearchModels>) -> SearchModels {
        match self.backend {
            ExecutionBackend::Agent(_) => SearchModels::Peer,
            ExecutionBackend::Model(_) => current
                .and_then(|models| models.with_active(self.search.clone()))
                .unwrap_or_else(|| SearchModels::new(&self.home, &self.cfg, self.search.clone())),
        }
    }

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
            self.opts.prompts.refresh()?;
        }
        self.opts.effort = self.effort;
        let mut setup = Setup {
            search: self.search_models(None),
            home: self.home,
            opts: self.opts,
            mcp_cfg,
            worktrees,
            cfg: Arc::new(self.cfg),
            env: self.env,
            backend: self.backend,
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
