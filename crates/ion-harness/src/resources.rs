//! Accepted coding resources and staged replacements for a session host.
use std::sync::Arc;

use crate::{
    ChildEnv, SearchModels,
    config::{Config, Route},
    mcp::{McpConfig, McpManager},
};

pub struct ToolScope {
    current: Resources,
}

#[must_use]
pub struct Resources {
    pub cfg: Arc<Config>,
    pub env: ChildEnv,
    pub web: crate::WebTools,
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
    pub fn new(
        cfg: Arc<Config>,
        mut env: ChildEnv,
        definitions: McpConfig,
        models: SearchModels,
    ) -> Self {
        env.deny(credential_names(&cfg, None));
        let mcp = manager(&definitions, &env);
        Self {
            current: Resources {
                web: crate::WebTools::new(&cfg.search, models),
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
    pub fn for_session(&self, cfg: Arc<Config>, models: SearchModels) -> Self {
        self.observe(&cfg, None);
        Self::new(
            cfg,
            self.current.env.latest(),
            self.current.definitions.clone(),
            models,
        )
    }

    pub fn current(&self) -> &Resources {
        &self.current
    }

    pub fn set_optional_tools(&mut self, names: &[&str], enabled: bool) {
        Arc::make_mut(&mut self.current.cfg).set_optional_tools(names, enabled);
    }

    pub fn set_search(&mut self, settings: crate::config::SearchSettings, web: crate::WebTools) {
        Arc::make_mut(&mut self.current.cfg).search = settings;
        self.current.web = web;
    }

    pub fn saved_preferences(&mut self, route: &Route) {
        if let Some(mut accepted) = self.current.route(&route.provider, &route.model, false) {
            accepted.default_effort = route.default_effort;
            accepted.fast = route.fast;
            Arc::make_mut(&mut self.current.cfg).update_route(accepted);
        }
    }

    pub fn observe(&self, cfg: &Config, route: Option<&Route>) {
        // Removing a credential from disk doesn't remove it from the process environment.
        self.current.env.observe(credential_names(cfg, route));
    }

    pub fn save_acp_effort(&mut self, id: &str, effort: Option<ion_ai::Effort>) {
        Arc::make_mut(&mut self.current.cfg).set_acp_effort(id, effort);
    }

    pub fn switch_model(&self, mut cfg: Config, models: SearchModels) -> Resources {
        // Neither the tool selection nor the live summarizer changes on model selection.
        cfg.default_tools
            .clone_from(&self.current.cfg.default_tools);
        self.observe(&cfg, None);
        cfg.search.clone_from(&self.current.cfg.search);
        let mut next = self.prepare(cfg, models, None);
        next.summary = self.current.summary.clone();
        next
    }

    /// Only a full reload supplies new MCP definitions. A new session may
    /// need fresh processes even when the definitions are unchanged.
    pub fn prepare(
        &self,
        cfg: Config,
        models: SearchModels,
        definitions: Option<McpConfig>,
    ) -> Resources {
        self.observe(&cfg, None);
        let env = self.current.env.latest();
        let web = if definitions.is_some() {
            self.current.web.reload_search(&cfg.search, models)
        } else {
            self.current.web.with_search(&cfg.search, models)
        };
        let replace = definitions.is_some() || !env.same_binding(&self.current.env);
        let definitions = definitions.unwrap_or_else(|| self.current.definitions.clone());
        let mcp = if replace {
            manager(&definitions, &env)
        } else {
            self.current.mcp()
        };
        let cfg = Arc::new(cfg);
        Resources {
            web,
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
        .chain(
            cfg.search
                .providers()
                .iter()
                .filter_map(|r| r.credential().map(str::to_owned)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BashTool;
    use ion_agent::Tool;

    #[test]
    fn exclusions_survive_rejected_changes_and_task_switches_without_rekeying_live_tools() {
        let env = ChildEnv::new(vec![], vec!["FIRST_CRED".into()]);
        let bash = BashTool::with_env(Default::default(), env.clone());
        let identity = bash.execution_identity();
        let allowed = env.clone().with_allow(&["NEXT_CRED".into()]);
        let a = ToolScope::new(
            Default::default(),
            env,
            McpConfig::default(),
            Default::default(),
        );
        let mut b = a.for_session(Default::default(), Default::default());
        let mut route = Route::new("local", "model", "http://127.0.0.1:1");
        route.api_key_env = Some("next_cred".into());
        let mut cfg = Config::default();
        cfg.update_route(route);
        let next = b.switch_model(cfg, Default::default());
        assert!(!next.env.same_binding(&a.current().env));
        assert!(b.finish(next, false).is_none());

        // Even an explicit MCP allow-list cannot undo credential scrubbing.
        let c = a.for_session(Default::default(), Default::default());
        for policy in [
            &allowed,
            &a.current().env,
            &b.current().env,
            &c.current().env,
        ] {
            for key in ["FIRST_CRED", "NEXT_CRED"] {
                assert!(!policy.permits(key.as_ref()));
                assert!(ChildEnv::default().permits(key.as_ref()));
            }
        }
        assert_eq!(bash.execution_identity(), identity);
        assert_ne!(
            BashTool::with_env(Default::default(), c.current().env.clone()).execution_identity(),
            identity
        );
    }
}
