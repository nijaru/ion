use std::sync::Arc;

use ion_agent::{RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};
use ion_harness::{
    config::{Config, ConfigError},
    mcp::{McpConfig, McpManager},
    resources::Resources,
    routes::ModelBinding,
};

use ion_ui::ProfileChange;

use super::Host;
use crate::setup::{
    peer,
    prepare::{Request, Selection},
};

pub(super) async fn close_manager(manager: Arc<McpManager>) -> Result<(), ToolError> {
    manager.close().await
}

impl Host<'_> {
    pub(super) fn accepted_setup(&self) -> crate::setup::Setup {
        let mut setup = self.setup.clone();
        let current = self.scope.borrow();
        let current = current.current();
        setup.cfg = current.cfg.clone();
        setup.env = current.env.clone();
        setup.search = current.web.models().clone();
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

    // Resolve from accepted preferences and launch flags, never from the old
    // catalog: a selected capability can be absent on the previous model.
    pub(super) fn search_update(
        &self,
        cfg: &Config,
        web: &ion_harness::WebTools,
        mut install: Vec<Arc<dyn ion_agent::Tool>>,
    ) -> Result<ToolUpdate, RuntimeError> {
        let defaults = cfg.default_tools.join(",");
        let selection = self
            .setup
            .opts
            .tool_selection((!defaults.is_empty()).then_some(&defaults));
        if selection.selects_search() {
            install.extend(web.search());
        }
        Ok(ToolUpdate::Patch {
            remove: vec!["web_search".into()],
            install: ToolCatalog::new(install)?,
        })
    }

    pub(super) async fn change_search(
        &self,
        session: &Session,
        settings: ion_harness::config::SearchSettings,
    ) -> Result<(), String> {
        use ion_ui::{ToolSetting, TuiHost};
        if self.tool_locked(ToolSetting::WebSearch) {
            return Err(format!(
                "{} is fixed by launch options",
                ToolSetting::WebSearch.label()
            ));
        }
        let before = self.scope.borrow().current().cfg.search.clone();
        let mut cfg = self.load_config().map_err(|err| err.to_string())?;
        if cfg.search != before {
            return Err("Search providers changed on disk; use /reload".into());
        }
        cfg.search = settings.clone();
        self.scope.borrow().observe(&cfg, None);
        let web = {
            let scope = self.scope.borrow();
            let web = &scope.current().web;
            web.with_search(&settings, web.models().clone())
        };
        let update = self
            .search_update(&self.scope.borrow().current().cfg, &web, vec![])
            .map_err(|e| e.to_string())?;
        session
            .update_tools(update)
            .await
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().set_search(settings.clone(), web);
        self.setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                if cfg.search != before {
                    return Err(ConfigError::Route(
                        "search.providers changed on disk; use /reload".into(),
                    ));
                }
                cfg.search = settings;
                Ok(())
            })
            .map_err(|err| {
                format!("Search providers changed for this session but could not be saved: {err}")
            })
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
        let mut setup = self.accepted_setup();
        if setting == ToolSetting::WebSearch {
            Arc::make_mut(&mut setup.cfg).set_optional_tools(setting.names(), enabled);
            let update = self
                .search_update(&setup.cfg, &self.scope.borrow().current().web, vec![])
                .map_err(|e| e.to_string())?;
            session
                .update_tools(update)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let tools: Vec<Arc<dyn ion_agent::Tool>> = match setting {
                ToolSetting::Subagents => vec![setup.subagent()],
                _ => ion_harness::builtin_tools(
                    &setup.env,
                    &self.scope.borrow().current().web,
                    setting.names(),
                )
                .ok_or_else(|| format!("{} is unavailable in this build", setting.label()))?,
            };
            session
                .set_tools_enabled(tools, enabled)
                .await
                .map_err(|e| e.to_string())?;
        }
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
    ) -> Result<ProfileChange, String> {
        self.reload_with(session, close_manager).await
    }

    pub(super) async fn reload_with(
        &self,
        session: &Session,
        close: impl AsyncFnOnce(Arc<McpManager>) -> Result<(), ToolError>,
    ) -> Result<ProfileChange, String> {
        let settings = session.settings().await.map_err(|err| err.to_string())?;
        let cfg = self.load_config().map_err(|err| err.to_string())?;
        let model = &settings.model;
        let selected = if let Some(peer) = peer::provider(&cfg, &model.provider.0) {
            Selection::agent(peer, model.clone(), None)
        } else {
            let route = self.binding(&cfg, &model.provider.0, &model.model.0);
            let binding = match route.as_ref() {
                Some(route) => match ModelBinding::current(&self.setup.home, route) {
                    Ok(binding) => binding,
                    Err(
                        ConfigError::Credential(_) | ConfigError::Wire(ion_ai::WireError::Auth(_)),
                    ) if !settings.model_available => {
                        ModelBinding::unavailable(Some(model.clone()))
                    }
                    Err(err) => return Err(err.to_string()),
                },
                None if settings.model_available => {
                    return Err("Current model is unavailable; choose /model".into());
                }
                None => ModelBinding::unavailable(Some(model.clone())),
            };
            Selection::native(binding, route, None, None)
        };
        let resolved = self
            .prepare(
                &selected,
                cfg,
                Request::Reload {
                    effort: settings.effort,
                    model_available: settings.model_available,
                },
            )
            .map_err(|err| err.to_string())?;
        let meta = resolved.meta;
        let definitions = self.load_mcp().map_err(|err| err.to_string())?;
        let setup = resolved
            .session(definitions.clone(), self.setup.worktrees.clone())
            .map_err(|err| err.to_string())?;
        if !settings.model_available
            && let ion_agent::ExecutionBackend::Model(active) = &setup.backend
        {
            super::verify_activation(
                session,
                Some(active),
                setup
                    .opts
                    .compaction
                    .summarizer
                    .as_ref()
                    .map(|r| &r.provider),
            )
            .await
            .map_err(|e| e.to_string())?;
        }
        let next = self.scope.borrow().prepare(
            (*setup.cfg).clone(),
            setup.search.clone(),
            Some(definitions),
        );
        let mcp = next.mcp();
        let web = next.web.clone();
        let out = async {
            let ((rt, workspace), setup) = tokio::task::spawn_blocking(move || {
                let rt = setup.runtime(settings.cwd, mcp.as_ref(), &web)?;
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
            self.prompts.replace(setup.opts.prompts);
            self.prefs.set(super::prefs(&setup.cfg));
            Ok(ProfileChange {
                meta,
                warnings: Vec::new(),
            })
        }
        .await;
        self.finish_change(next, out, close).await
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
        model: &ion_ai::ModelRef,
        search: ion_harness::SearchModels,
    ) -> Result<(ToolUpdate, Resources), RuntimeError> {
        let next = self.scope.borrow().switch_model(cfg, model, search);
        let mut setup = self.setup.clone();
        setup.model = model.clone();
        let subagents = session.catalog().active().spec("subagent").is_some();
        setup.cfg = next.cfg.clone();
        if next.env.same_binding(&self.scope.borrow().current().env) {
            let mut overlay = Vec::new();
            if subagents {
                overlay.push(setup.subagent())
            }
            let update = self.search_update(&next.cfg, &next.web, overlay)?;
            return Ok((update, next));
        }
        setup.env = next.env.clone();
        let update = setup.harness(next.mcp().as_ref(), &next.web)?.into_update();
        Ok((update, next))
    }

    pub(super) async fn finish_change(
        &self,
        next: Resources,
        mut result: Result<ProfileChange, String>,
        close: impl AsyncFnOnce(Arc<McpManager>) -> Result<(), ToolError>,
    ) -> Result<ProfileChange, String> {
        // Publish the accepted scope synchronously before yielding to cleanup.
        // A reused manager is still live and must never be closed here.
        let obsolete = self.scope.borrow_mut().finish(next, result.is_ok());
        if let Some(manager) = obsolete
            && let Err(err) = close(manager).await
        {
            match &mut result {
                Ok(change) => change
                    .warnings
                    .push(format!("could not retire old MCP resources: {err}")),
                Err(reason) => {
                    reason.push_str(&format!("; could not close unused MCP resources: {err}"))
                }
            }
        }
        result
    }
}
