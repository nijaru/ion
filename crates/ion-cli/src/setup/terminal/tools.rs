use std::sync::Arc;

use ion_coding::{
    config::{Config, ConfigError, Route},
    mcp::McpConfig,
    resources::Resources,
};
use ion_runtime::{RestoreTools, RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};

use super::Host;
use crate::setup::profile::Options;

impl Host<'_> {
    pub(super) async fn change_tool(
        &self,
        session: &Session,
        setting: ion_tui::ToolSetting,
        enabled: bool,
    ) -> Result<(), String> {
        use ion_tui::{ToolSetting, TuiHost};
        if self.tool_locked(setting) {
            return Err(format!("{} is fixed by launch options", setting.label()));
        }
        // A toggle must not load routes or tools from an unaccepted disk profile.
        let mut setup = self.setup.clone();
        setup.cfg = self.scope.borrow().current().cfg.clone();
        let tool = match setting {
            ToolSetting::Subagents => setup.subagent(),
            ToolSetting::CodeExec => Arc::new(ion_coding::code_mode::CodeExecTool::default()),
        };
        session
            .set_tool_enabled(tool, enabled)
            .await
            .map_err(|e| e.to_string())?;
        let edit = |cfg: &mut Config| match setting {
            ToolSetting::Subagents => cfg.set_subagents(enabled),
            ToolSetting::CodeExec => cfg.set_code_exec(enabled),
        };
        edit(Arc::make_mut(&mut setup.cfg));
        self.scope
            .borrow_mut()
            .set_default_tools(setup.cfg.default_tools.clone());
        setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                edit(cfg);
                Ok(())
            })
            .map_err(|err| {
                format!(
                    "{} changed; could not save preference: {err}",
                    setting.label()
                )
            })
    }

    pub(super) async fn reload_resources(
        &self,
        session: &Session,
    ) -> Result<ion_tui::Reload, String> {
        self.reload_with(session, |next, accepted| self.retire(next, accepted))
            .await
    }

    pub(super) async fn reload_with(
        &self,
        session: &Session,
        retire: impl AsyncFnOnce(Resources, bool) -> Result<(), ToolError>,
    ) -> Result<ion_tui::Reload, String> {
        let settings = session.settings().await.map_err(|err| err.to_string())?;
        let mut setup = self.setup.clone();
        let cfg = setup.home.load().map_err(|err| err.to_string())?;
        let route = self.route_in(&cfg, &settings.model.provider.0, &settings.model.model.0);
        let meta = self.meta(&cfg, route.as_ref());
        crate::setup::check_effort(route.as_ref(), settings.effort)
            .map_err(|err| format!("{err}; choose /thinking first"))?;
        setup.client = match route.as_ref() {
            Some(route) => match super::build_provider(&setup.home, route) {
                Ok(client) => client,
                Err(err)
                    if !settings.model_available
                        && (matches!(
                            err.downcast_ref::<ConfigError>(),
                            Some(ConfigError::Credential(_))
                        ) || matches!(
                            err.downcast_ref::<ion_wire::WireError>(),
                            Some(ion_wire::WireError::Auth(_))
                        )) =>
                {
                    super::unavailable_route(None).0
                }
                Err(err) => return Err(err.to_string()),
            },
            None if settings.model_available => {
                return Err("Current model route is unavailable; choose /model".into());
            }
            None => super::unavailable_route(None).0,
        };
        if settings.model_available && !setup.client.available() {
            return Err("Current model is unavailable; run /login or choose /model".into());
        }
        setup.model = settings.model;
        let definitions = self.load_mcp().map_err(|err| err.to_string())?;
        let next = self
            .scope
            .borrow_mut()
            .prepare(cfg, route.as_ref(), Some(definitions));
        setup.env = next.env.clone();
        setup.cfg = next.cfg.clone();
        setup.opts = Options::from(self.cli);
        setup.opts.effort = settings.effort;
        let mcp = next.mcp();
        let out = async {
            setup
                .opts
                .prepare(
                    &setup.cfg.compaction,
                    route.as_ref().and_then(Route::effective_context_window),
                    setup.resolver(!settings.model_available),
                )
                .map_err(|err| err.to_string())?;
            let ((rt, skills), setup) = tokio::task::spawn_blocking(move || {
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
            self.skills.replace(skills);
            self.tuning.replace(setup.opts.tuning);
            self.prefs.set(super::prefs(&setup.cfg));
            Ok::<_, String>(())
        }
        .await;
        let retired = retire(next, out.is_ok()).await;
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
        let mcp = next.mcp();
        let tools = setup.tools(mcp.as_ref())?;
        let restorer = mcp.map(|m| m as Arc<dyn RestoreTools>);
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
