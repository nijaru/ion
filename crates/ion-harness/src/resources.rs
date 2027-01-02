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

    pub fn switch_model(
        &self,
        disk: Config,
        model: &ion_ai::ModelRef,
        models: SearchModels,
    ) -> Resources {
        // Scrub every observed credential, even for routes we don't accept.
        self.observe(&disk, None);
        let mut cfg = (*self.current.cfg).clone();
        cfg.select_connection(&disk, model);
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
    fn selecting_a_connection_does_not_import_new_or_regrouped_worker_routes() {
        let mut cfg = Config::default();
        let lead = Route::new("local", "lead", "http://localhost:8000");
        let worker = Route::new("local", "worker", "http://localhost:8001");
        cfg.update_route(lead.clone());
        cfg.update_route(worker.clone());
        let mut disk = cfg.clone();
        disk.update_route(lead.for_model("worker", None));
        disk.update_route(lead.for_model("new", None));
        cfg.select_connection(&disk, &crate::routes::model_ref(&lead));
        assert_eq!(cfg.route("local", "worker"), Some(worker));
        assert!(cfg.route("local", "new").is_none());
    }

    #[test]
    fn switching_owner_never_keeps_both_peer_and_native_bindings() {
        let mut native = Config::default();
        let route = Route::new("lab", "model", "http://localhost:8000");
        let model = crate::routes::model_ref(&route);
        native.update_route(route);
        let mut peer = Config::default();
        peer.acp.push(crate::config::AcpProvider {
            id: "lab".into(),
            command: vec!["unused".into()],
            models_command: None,
            tool_bridge: false,
        });
        peer.set_acp_effort("lab/model", Some(ion_ai::Effort::High));
        let mut accepted = native.clone();
        accepted.select_connection(&peer, &model);
        assert!(accepted.providers.is_empty());
        assert_eq!(accepted.acp, peer.acp);
        assert_eq!(accepted.acp_effort("lab/model"), Some(ion_ai::Effort::High));
        accepted.select_connection(&native, &model);
        assert_eq!(accepted.providers, native.providers);
        assert!(accepted.acp.is_empty() && accepted.acp_preferences.is_empty());
    }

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
        let model = crate::routes::model_ref(&route);
        cfg.update_route(route);
        let next = b.switch_model(cfg, &model, Default::default());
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
