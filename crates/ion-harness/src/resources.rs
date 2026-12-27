//! Accepted coding resources and staged replacements for a session host.
use std::sync::Arc;

use crate::{
    ChildEnv,
    config::{Config, Route},
    mcp::{McpConfig, McpManager},
};

pub struct ToolScope {
    current: Resources,
    seen: ChildEnv,
}

#[must_use]
pub struct Resources {
    pub cfg: Arc<Config>,
    pub env: ChildEnv,
    summary: Arc<Config>,
    definitions: McpConfig,
    mcp: Option<Arc<McpManager>>,
}

impl Resources {
    pub fn mcp(&self) -> Option<Arc<McpManager>> {
        self.mcp.clone()
    }

    pub fn route(&self, provider: &str, model: &str, summary: bool) -> Option<Route> {
        let cfg = if summary { &self.summary } else { &self.cfg };
        cfg.bound_route(provider, model)
    }
}

impl ToolScope {
    pub fn new(cfg: Arc<Config>, env: ChildEnv, definitions: McpConfig) -> Self {
        let mcp = manager(&definitions, &env);
        Self {
            seen: env.clone(),
            current: Resources {
                summary: cfg.clone(),
                cfg,
                env,
                definitions,
                mcp,
            },
        }
    }

    /// Inherit accepted definitions and credential exclusions, never live
    /// connections or a process launched for a different session.
    pub fn for_session(&mut self, mut cfg: Config, route: Option<&Route>) -> Self {
        if let Some(route) = route {
            cfg.update_route(route.clone());
        }
        self.observe(&cfg, None);
        Self::new(
            Arc::new(cfg),
            self.seen.clone(),
            self.current.definitions.clone(),
        )
    }

    pub fn current(&self) -> &Resources {
        &self.current
    }

    pub fn set_optional_tools(&mut self, names: &[&str], enabled: bool) {
        Arc::make_mut(&mut self.current.cfg).set_optional_tools(names, enabled);
    }

    pub fn saved_preferences(&mut self, route: &Route) {
        if let Some(mut accepted) = self.current.route(&route.provider, &route.model, false) {
            accepted.default_effort = route.default_effort;
            accepted.fast = route.fast;
            Arc::make_mut(&mut self.current.cfg).update_route(accepted);
        }
    }

    pub fn observe(&mut self, cfg: &Config, route: Option<&Route>) {
        // Removing a credential from disk doesn't remove it from the process environment.
        self.seen.deny(credential_names(cfg, route));
    }

    pub fn switch_model(&mut self, mut cfg: Config, route: &Route) -> Resources {
        // Neither the tool selection nor the live summarizer changes on model selection.
        cfg.default_tools
            .clone_from(&self.current.cfg.default_tools);
        let mut next = self.prepare(cfg, Some(route), None);
        next.summary = self.current.summary.clone();
        next
    }

    /// Only a full reload supplies new MCP definitions. A new session may
    /// need fresh processes even when the definitions are unchanged.
    pub fn prepare(
        &mut self,
        mut cfg: Config,
        route: Option<&Route>,
        definitions: Option<McpConfig>,
    ) -> Resources {
        if let Some(route) = route {
            cfg.update_route(route.clone());
        }
        self.observe(&cfg, None);
        let env = self.seen.clone();
        let replace = definitions.is_some() || env != self.current.env;
        let definitions = definitions.unwrap_or_else(|| self.current.definitions.clone());
        let mcp = if replace {
            manager(&definitions, &env)
        } else {
            self.current.mcp()
        };
        let cfg = Arc::new(cfg);
        Resources {
            summary: cfg.clone(),
            cfg,
            env,
            definitions,
            mcp,
        }
    }

    /// Return only a displaced or rejected manager. The caller must join the
    /// previous session's workers before closing a displaced manager.
    #[must_use]
    pub fn finish(&mut self, mut next: Resources, accepted: bool) -> Option<Arc<McpManager>> {
        if accepted {
            std::mem::swap(&mut self.current, &mut next);
        }
        next.mcp.filter(|old| {
            self.current
                .mcp
                .as_ref()
                .is_none_or(|live| !Arc::ptr_eq(live, old))
        })
    }
}

pub fn manager(cfg: &McpConfig, env: &ChildEnv) -> Option<Arc<McpManager>> {
    (!cfg.is_empty()).then(|| Arc::new(McpManager::with_env(cfg.clone(), env.clone())))
}

pub fn credential_names<'a>(
    cfg: &'a Config,
    route: Option<&'a Route>,
) -> impl Iterator<Item = String> + 'a {
    cfg.providers
        .iter()
        .filter_map(|p| p.api_key_env.clone())
        .chain(route.and_then(|r| r.api_key_env.clone()))
}
