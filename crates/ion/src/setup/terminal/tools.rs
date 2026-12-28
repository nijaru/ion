use std::sync::Arc;

use ion_agent::{RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};
use ion_harness::{
    config::{Config, ConfigError, Route},
    mcp::McpConfig,
    resources::Resources,
    routes::{bind, check_effort},
};

use super::Host;

impl Host<'_> {
    pub(super) fn accepted_setup(&self) -> crate::setup::Setup {
        let mut setup = self.setup.clone();
        let current = self.scope.borrow();
        let current = current.current();
        setup.cfg = current.cfg.clone();
        setup.env = current.env.clone();
        setup
    }

    pub(super) async fn refresh_subagent(&self, session: &Session) -> Result<(), String> {
        if session.catalog().active().spec("subagent").is_none() {
            return Ok(());
        }
        session
            .set_tool_enabled(self.accepted_setup().subagent(), true)
            .await
            .map_err(|err| format!("could not refresh subagent routes: {err}; use /reload"))
    }

    pub(super) async fn change_tool(
        &self,
        session: &Session,
        setting: ion_ui::ToolSetting,
        enabled: bool,
    ) -> Result<(), String> {
        use ion_ui::{ToolSetting, TuiHost};
        if self.tool_locked(setting) {
            return Err(format!("{} is fixed by launch options", setting.label()));
        }
        let setup = self.accepted_setup();
        let tools: Vec<Arc<dyn ion_agent::Tool>> = match setting {
            ToolSetting::Subagents => vec![setup.subagent()],
            _ => ion_harness::builtin_tools(&setup.env, setting.names())
                .ok_or_else(|| format!("{} is unavailable in this build", setting.label()))?,
        };
        session
            .set_tools_enabled(tools, enabled)
            .await
            .map_err(|e| e.to_string())?;
        let names = setting.names();
        self.scope.borrow_mut().set_optional_tools(names, enabled);
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.set_optional_tools(names, enabled);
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
    ) -> Result<ion_ui::Reload, String> {
        self.reload_with(session, |next, accepted| self.retire(next, accepted))
            .await
    }

    pub(super) async fn reload_with(
        &self,
        session: &Session,
        retire: impl AsyncFnOnce(Resources, bool) -> Result<(), ToolError>,
    ) -> Result<ion_ui::Reload, String> {
        let settings = session.settings().await.map_err(|err| err.to_string())?;
        let mut setup = self.setup.clone();
        let cfg = self.load_config().map_err(|err| err.to_string())?;
        let route = self.binding(&cfg, &settings.model.provider.0, &settings.model.model.0);
        let peer = super::super::peer::provider(&cfg, &settings.model.provider.0);
        let meta = match &peer {
            Some(p) => self.peer_meta(&cfg, p, &super::super::reopen::route_id(&settings.model)),
            None => self.setup.meta(&cfg, route.as_ref()),
        };
        check_effort(route.as_ref(), settings.effort)
            .map_err(|err| format!("{err}; choose /thinking first"))?;
        setup.backend = if let Some(peer) = peer {
            setup.opts.check_peer().map_err(|e| e.to_string())?;
            super::super::peer::backend(&peer, &self.scope.borrow().current().env)
                .map_err(|e| e.to_string())?
        } else {
            ion_agent::ExecutionBackend::Model(match route.as_ref() {
                Some(route) => match bind(&setup.home, route) {
                    Ok((client, _)) => client,
                    Err(
                        ConfigError::Credential(_) | ConfigError::Wire(ion_ai::WireError::Auth(_)),
                    ) if !settings.model_available => super::unavailable_route(None).0,
                    Err(err) => return Err(err.to_string()),
                },
                None if settings.model_available => {
                    return Err("Current model is unavailable; choose /model".into());
                }
                None => super::unavailable_route(None).0,
            })
        };
        if settings.model_available && setup.backend.provider().is_some_and(|p| !p.available()) {
            return Err("Current model is unavailable; run /login or choose /model".into());
        }
        setup.model = settings.model;
        let definitions = self.load_mcp().map_err(|err| err.to_string())?;
        let next = self
            .scope
            .borrow()
            .prepare(cfg, route.as_ref(), Some(definitions));
        setup.env = next.env.clone();
        setup.cfg = next.cfg.clone();
        // Reload tools and prompts, never the launch's access boundary.
        setup.opts.tuning = self.cli.tuning.clone();
        setup.opts.effort = settings.effort;
        let mcp = next.mcp();
        let out = async {
            setup
                .opts
                .prepare(
                    &setup.cfg.compaction,
                    route.as_ref().and_then(Route::effective_context_window),
                    setup.routes(!settings.model_available),
                )
                .map_err(|err| err.to_string())?;
            let ((rt, workspace), setup) = tokio::task::spawn_blocking(move || {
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
            self.workspace.replace(workspace);
            self.tuning.replace(setup.opts.tuning);
            self.prefs.set(super::prefs(&setup.cfg));
            Ok::<_, String>(())
        }
        .await;
        let retired = retire(next, out.is_ok()).await;
        match (out, retired) {
            (Ok(()), retired) => Ok(ion_ui::Reload {
                meta,
                retired: retired.map_err(|err| err.to_string()),
            }),
            (Err(err), Ok(())) => Err(err),
            (Err(err), Err(cleanup)) => Err(format!(
                "{err}; could not close unused MCP resources: {cleanup}"
            )),
        }
    }

    pub(super) fn load_mcp(&self) -> Result<McpConfig, ion_harness::mcp::McpConfigError> {
        if !self.setup.opts.external_tools() {
            Ok(McpConfig::default())
        } else {
            McpConfig::load(&self.setup.home)
        }
    }

    pub(super) fn prepare_tools(
        &self,
        session: &Session,
        cfg: Config,
        route: Option<&Route>,
    ) -> Result<(Option<ToolUpdate>, Resources), RuntimeError> {
        let next = self.scope.borrow().switch_model(cfg, route);
        let mut setup = self.setup.clone();
        let subagents = session.catalog().active().spec("subagent").is_some();
        setup.cfg = next.cfg.clone();
        if next.env.same_binding(&self.scope.borrow().current().env) {
            let update = if subagents {
                Some(ToolUpdate::Overlay(ToolCatalog::new([setup.subagent()])?))
            } else {
                None
            };
            return Ok((update, next));
        }
        setup.env = next.env.clone();
        let update = setup.harness(next.mcp().as_ref())?.into_update();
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
