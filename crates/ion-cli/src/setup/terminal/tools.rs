use std::sync::Arc;

use ion_coding::{
    ChildEnv,
    config::{Config, Route},
    mcp::{McpConfig, McpManager},
};
use ion_runtime::{RestoreTools, RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};

use super::{Host, credential_names};
use crate::setup::profile::Options;

pub(super) enum Replacement {
    Unchanged,
    Routes(Arc<Config>),
    Tools {
        cfg: Arc<Config>,
        env: ChildEnv,
        mcp: Option<Arc<McpManager>>,
    },
}

impl Host<'_> {
    pub(super) async fn change_subagents(
        &self,
        session: &Session,
        enabled: bool,
    ) -> Result<(), String> {
        use ion_tui::TuiHost;

        if self.subagents_locked() {
            return Err("Subagents are fixed by invocation options".into());
        }
        let mut setup = self.setup.clone();
        // A tool toggle must not activate routes outside the accepted profile.
        setup.cfg = self.scope.borrow().cfg.clone();
        let tool = setup.subagent();
        session
            .set_tool_enabled(tool, enabled)
            .await
            .map_err(|err| err.to_string())?;
        self.subagents.set(Some(enabled));
        setup
            .home
            .update_config::<_, ion_coding::config::ConfigError>(|cfg| {
                cfg.set_subagents(enabled);
                Ok(())
            })
            .map_err(|err| format!("Subagents changed; could not save preference: {err}"))
    }

    pub(super) async fn reload_resources(
        &self,
        session: &Session,
    ) -> Result<ion_tui::Reload, String> {
        let settings = session.settings().await.map_err(|err| err.to_string())?;
        let mut setup = self.setup.clone();
        let cfg = setup.home.load().map_err(|err| err.to_string())?;
        let route = self
            .route_in(&cfg, &settings.model.provider.0, &settings.model.model.0)
            .ok_or_else(|| "Current model route is unavailable; choose /model".to_owned())?;
        let meta = self.meta(&cfg, Some(&route));
        setup.env = self.child_env(&cfg, Some(&route));
        setup.cfg = Arc::new(cfg);
        setup.opts = Options::from(self.cli);
        setup.opts.subagents = self.subagents.get();
        setup.opts.effort = settings.effort;
        crate::setup::check_effort(Some(&route), settings.effort)
            .map_err(|err| format!("{err}; choose /thinking first"))?;
        setup.client = super::build_provider(&setup.home, &route).map_err(|err| err.to_string())?;
        if !setup.client.available() {
            return Err("Current model is unavailable; run /login or choose /model".into());
        }
        setup.model = settings.model;
        setup
            .opts
            .prepare(
                &setup.cfg.compaction,
                route.effective_context_window(),
                setup.resolver(false),
            )
            .map_err(|err| err.to_string())?;
        setup.mcp_cfg = self.load_mcp().map_err(|err| err.to_string())?;
        let mcp = setup.mcp();
        let next = Replacement::Tools {
            cfg: setup.cfg.clone(),
            env: setup.env.clone(),
            mcp: mcp.clone(),
        };
        let out = async {
            let (rt, setup) = tokio::task::spawn_blocking(move || {
                let rt = setup.runtime(settings.cwd, mcp.as_ref())?;
                Ok::<_, RuntimeError>((rt, setup))
            })
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
            session
                .reload_profile(rt.profile().clone())
                .await
                .map_err(|err| err.to_string())?;
            self.tuning.replace(setup.opts.tuning);
            self.prefs.set(super::prefs(&setup.cfg));
            self.scope.borrow_mut().mcp_cfg = setup.mcp_cfg;
            Ok::<_, String>(())
        }
        .await;
        let retired = self.retire(next, out.is_ok()).await;
        match (out, retired) {
            (Ok(()), retired) => Ok(ion_tui::Reload {
                meta,
                retired: retired.map_err(|err| err.to_string()),
            }),
            (Err(err), Ok(())) => Err(err),
            (Err(err), Err(cleanup)) => Err(format!(
                "{err}; could not close unused MCP resources: {cleanup}"
            )),
        }
    }

    pub(super) fn load_mcp(&self) -> Result<McpConfig, ion_coding::mcp::McpConfigError> {
        if self.cli.read_only || self.cli.tuning.no_tools {
            Ok(McpConfig::default())
        } else {
            McpConfig::load(&self.setup.home)
        }
    }

    pub(super) fn child_env(&self, cfg: &Config, route: Option<&Route>) -> ChildEnv {
        let mut scope = self.scope.borrow_mut();
        // An edit doesn't remove the old credential's value from the parent environment.
        scope.seen.deny(credential_names(cfg, route));
        scope.seen.clone()
    }

    pub(super) fn prepare_tools(
        &self,
        session: &Session,
        mut cfg: Config,
        route: Option<&Route>,
    ) -> Result<(Option<ToolUpdate>, Replacement), RuntimeError> {
        let env = self.child_env(&cfg, route);
        let mut setup = self.setup.clone();
        let scope = self.scope.borrow();
        let subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
        // Route changes don't select new tools until a full reload.
        cfg.default_tools.clone_from(&scope.cfg.default_tools);
        setup.cfg = Arc::new(cfg);
        if env == scope.env {
            let update = if subagents {
                Some(ToolUpdate::Overlay(ToolCatalog::new([setup.subagent()])?))
            } else {
                None
            };
            return Ok((update, Replacement::Routes(setup.cfg)));
        }
        setup.env = env.clone();
        setup.opts.subagents = Some(subagents);
        setup.mcp_cfg = scope.mcp_cfg.clone();
        let mcp = setup.mcp();
        let tools = setup.tools(mcp.as_ref())?;
        let restorer = mcp.clone().map(|m| m as Arc<dyn RestoreTools>);
        let update = ToolUpdate::Replace(tools, restorer);
        Ok((
            Some(update),
            Replacement::Tools {
                cfg: setup.cfg,
                env,
                mcp,
            },
        ))
    }

    pub(super) async fn retire(&self, next: Replacement, accepted: bool) -> Result<(), ToolError> {
        let old = match next {
            Replacement::Routes(cfg) if accepted => {
                self.scope.borrow_mut().cfg = cfg;
                None
            }
            Replacement::Tools { cfg, env, mcp } if accepted => {
                let mut scope = self.scope.borrow_mut();
                scope.cfg = cfg;
                scope.env = env;
                std::mem::replace(&mut scope.mcp, mcp)
            }
            Replacement::Tools { mcp, .. } => mcp,
            Replacement::Routes(_) | Replacement::Unchanged => None,
        };
        if let Some(old) = old {
            old.close().await?;
        }
        Ok(())
    }
}
