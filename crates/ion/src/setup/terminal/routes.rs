use super::Host;
use crate::{
    Result,
    setup::{
        build_provider, input, profile,
        reopen::route_id,
        routes::{check_effort, custom_model, model_ref},
    },
};
use ion_agent::Session;
use ion_ai::{Effort, ModelRef};
use ion_harness::config::{Config, Route};
use ion_harness::routes::ModelRoute;
use ion_ui::{ModelMeta, ModelPricing, ModelSave, ModelSwitch};

impl Host<'_> {
    pub(super) fn route(&self, id: &str, summary: bool) -> Option<Route> {
        let (provider, model) = id.split_once('/')?;
        self.scope
            .borrow()
            .current()
            .route(provider, model, summary)
    }

    // A memory-only launch has no disk binding. Keep it only while the
    // original connection is still unambiguous; never follow a replacement.
    pub(super) fn temporary_route(&self, cfg: &Config) -> Option<Route> {
        let setup = self.setup;
        if !setup.temporary_model {
            return None;
        }
        let (p, m) = (&setup.model.provider.0, &setup.model.model.0);
        let route = custom_model(cfg, p, m).ok()?;
        (setup.cfg.route(p, m).as_ref() == Some(&route)).then_some(route)
    }

    pub(super) fn binding(&self, cfg: &Config, provider: &str, model: &str) -> Option<Route> {
        cfg.bound_route(provider, model).or_else(|| {
            self.temporary_route(cfg)
                .filter(|r| r.provider == provider && r.model == model)
        })
    }

    fn route_in(&self, cfg: &Config, provider: &str, model: &str) -> Option<Route> {
        let cache = self.discovered.lock().ok()?;
        let configured = self.binding(cfg, provider, model);
        let found = cache
            .routes(cfg)
            .find(|r| r.provider == provider && r.model == model);
        if let Some(mut route) = configured {
            if route.context_window.is_none()
                && let Some(window) = found.and_then(|r| r.reported_context_window)
            {
                route.reported_context_window = Some(window);
            }
            return Some(route);
        }
        found.cloned()
    }

    pub(super) fn client(&self, route: &Route) -> std::result::Result<ModelRoute, String> {
        let client = build_provider(&self.setup.home, route).map_err(|err| err.to_string())?;
        Ok((client, model_ref(route)))
    }

    fn configured(&self, id: &str) -> Result<(Config, Route)> {
        let cfg = self.setup.home.load()?;
        let route = id
            .split_once('/')
            .and_then(|(p, m)| self.route_in(&cfg, p, m));
        self.scope.borrow().observe(&cfg, route.as_ref());
        let route =
            route.ok_or_else(|| input(format!("unknown route {id}; configure it with ion use")))?;
        Ok((cfg, route))
    }

    pub(super) fn meta(&self, cfg: &Config, route: Option<&Route>) -> ModelMeta {
        let window = route.and_then(Route::effective_context_window);
        ModelMeta {
            context_window: profile::context_window(
                self.setup.opts.tuning.context_window,
                window,
                &cfg.compaction,
            ),
            default_effort: route.and_then(|r| r.default_effort),
            efforts: route.map(Route::efforts),
            fast: route.is_some_and(|r| r.fast && r.supports_priority()),
            pricing: route
                .and_then(|r| r.effective_pricing())
                .map(|p| ModelPricing {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                    cache_write: p.cache_write,
                }),
        }
    }

    pub(super) fn remember(
        &self,
        mut selected: Route,
        options: ion_ui::ModelOptions,
    ) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                let current = self.route_in(cfg, &selected.provider, &selected.model);
                if current.as_ref() != Some(&selected) {
                    return Err(input("route changed during selection").into());
                }
                if options.save != ModelSave::Temporary {
                    selected.default_effort = options.effort.or(selected.default_effort);
                    if let Some(fast) = options.fast {
                        selected.fast = fast;
                    }
                    let id = format!("{}/{}", selected.provider, selected.model);
                    match options.save {
                        ModelSave::Pin => {
                            cfg.default_model = Some(id.clone());
                            cfg.last_model = None;
                        }
                        ModelSave::Unpin => {
                            if cfg.default_model.as_ref() != Some(&id) {
                                return Err(input("pinned model changed during selection").into());
                            }
                            cfg.default_model = None;
                        }
                        _ => {}
                    }
                    if cfg.default_model.is_none() {
                        cfg.last_model = Some(id);
                    }
                }
                cfg.update_route(selected.clone());
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().saved_preferences(&selected);
        Ok(())
    }

    pub(super) async fn switch_route(
        &self,
        session: &Session,
        id: &str,
        options: ion_ui::ModelOptions,
    ) -> std::result::Result<ModelSwitch, String> {
        let ion_ui::ModelOptions { effort, save, fast } = options;
        let (cfg, route) = self.configured(id).map_err(|e| e.to_string())?;
        let fast = fast.unwrap_or_else(|| route.fast && route.supports_priority());
        let client = (
            super::super::provider_with_speed(&self.setup.home, &route, fast)
                .map_err(|e| e.to_string())?,
            model_ref(&route),
        );
        let mut meta = self.meta(&cfg, Some(&route));
        meta.fast = fast;
        // A discovered endpoint must be resolvable on resume without rediscovery.
        let persist = save != ModelSave::Temporary
            || self.binding(&cfg, &route.provider, &route.model).as_ref() != Some(&route);
        let (tools, next) = self
            .prepare_tools(session, cfg, &route)
            .map_err(|e| e.to_string())?;
        let selected = ModelSwitch::apply(session, client, meta, effort, tools).await;
        let retired = self
            .retire(next, selected.is_ok())
            .await
            .map_err(|e| e.to_string());
        let mut selected = selected.map_err(|err| match &retired {
            Ok(()) => err,
            Err(cleanup) => format!("{err}; closing unused tools: {cleanup}"),
        })?;
        if persist {
            match self.remember(route, options) {
                Ok(()) => {
                    if save != ModelSave::Temporary {
                        selected.meta.default_effort = effort.or(selected.meta.default_effort);
                    }
                    if let Err(err) = self.refresh_subagent(session).await {
                        selected.warnings.push(err);
                    }
                }
                Err(err) => {
                    let what = if save == ModelSave::Temporary {
                        "the model for resume"
                    } else {
                        "model preferences"
                    };
                    selected
                        .warnings
                        .push(format!("could not save {what}: {err}"));
                }
            }
        }
        if let Err(err) = retired {
            selected
                .warnings
                .push(format!("could not retire old tools: {err}"));
        }
        Ok(selected)
    }

    pub(super) async fn save_effort(
        &self,
        session: &Session,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        let (provider, id) = (&model.provider.0, &model.model.0);
        let accepted = self
            .scope
            .borrow()
            .current()
            .route(provider, id, false)
            .ok_or_else(|| format!("Unknown route {}", route_id(model)))?;
        let saved = self
            .setup
            .home
            .update_config(|cfg| -> Result<Route> {
                let mut route = self
                    .route_in(cfg, provider, id)
                    .ok_or_else(|| input(format!("unknown route {}", route_id(model))))?;
                // The picker displays the session's snapshot. Check it under
                // the config lock before replacing another session's preference.
                if route.connection() != accepted.connection()
                    || route.enabled_efforts != accepted.enabled_efforts
                    || (route.default_effort != accepted.default_effort
                        && route.default_effort != effort)
                {
                    return Err(input("Model settings changed; /reload before saving").into());
                }
                check_effort(Some(&route), effort)?;
                route.default_effort = effort;
                cfg.update_route(route.clone());
                Ok(route)
            })
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().saved_preferences(&saved);
        self.refresh_subagent(session)
            .await
            .map_err(|err| format!("Thinking preference saved, but {err}"))
    }
}
