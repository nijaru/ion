use std::sync::Arc;

use ion_coding::{
    config::{Config, Route},
    mcp::McpConfig,
    resources::Resources,
};
use ion_runtime::{RestoreTools, RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};

use super::Host;
use crate::setup::profile::Options;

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
        setup.cfg = self.scope.borrow().current().cfg.clone();
        let tool = setup.subagent();
        session
            .set_tool_enabled(tool, enabled)
            .await
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().subagents = Some(enabled);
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
        let definitions = self.load_mcp().map_err(|err| err.to_string())?;
        let next = self
            .scope
            .borrow_mut()
            .prepare(cfg, Some(&route), Some(definitions));
        setup.env = next.env.clone();
        setup.cfg = next.cfg.clone();
        setup.opts = Options::from(self.cli);
        setup.opts.subagents = self.scope.borrow().subagents;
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
        let mcp = next.mcp();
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

    pub(super) fn prepare_tools(
        &self,
        session: &Session,
        cfg: Config,
        route: &Route,
    ) -> Result<(Option<ToolUpdate>, Resources), RuntimeError> {
        let next = self.scope.borrow_mut().switch_model(cfg, route);
        let mut setup = self.setup.clone();
        let subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
        setup.cfg = next.cfg.clone();
        if next.env == self.scope.borrow().current().env {
            let update = if subagents {
                Some(ToolUpdate::Overlay(ToolCatalog::new([setup.subagent()])?))
            } else {
                None
            };
            return Ok((update, next));
        }
        setup.env = next.env.clone();
        setup.opts.subagents = Some(subagents);
        let mcp = next.mcp();
        let tools = setup.tools(mcp.as_ref())?;
        let restorer = mcp.clone().map(|m| m as Arc<dyn RestoreTools>);
        let update = ToolUpdate::Replace(tools, restorer);
        Ok((Some(update), next))
    }

    pub(super) async fn retire(&self, next: Resources, accepted: bool) -> Result<(), ToolError> {
        let old = self.scope.borrow_mut().finish(next, accepted);
        if let Some(old) = old {
            old.close().await?;
        }
        Ok(())
    }
}
