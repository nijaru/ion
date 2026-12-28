use super::{Host, Setup};
use crate::{
    Result,
    setup::{input, peer, profile, reopen::route_id, routes::custom_model},
};
use ion_agent::Session;
use ion_ai::{Effort, ModelRef};
use ion_harness::config::{AcpProvider, Config, Credentials, Route};
use ion_harness::routes::{ModelBinding, check_effort};
use ion_ui::{ModelMeta, ModelPricing, ModelSave, ModelSwitch};

enum Choice {
    Model(Route),
    Agent(AcpProvider),
    Unconfigured,
}

impl Choice {
    fn route(&self) -> Option<&Route> {
        match self {
            Self::Model(route) => Some(route),
            _ => None,
        }
    }
}

struct Resolved {
    cfg: Config,
    backend: (ion_agent::ExecutionBackend, ModelRef),
    meta: ModelMeta,
    choice: Choice,
    env: Option<String>,
    persist: bool,
}

impl Resolved {
    fn owner(&self) -> Option<&str> {
        match &self.backend.0 {
            ion_agent::ExecutionBackend::Agent(peer) => Some(peer.peer_id()),
            ion_agent::ExecutionBackend::Model(_) => None,
        }
    }
}

fn remember_id(cfg: &mut Config, id: &str, save: ModelSave) -> Result<()> {
    match save {
        ModelSave::Pin => {
            cfg.default_model = Some(id.into());
            cfg.last_model = None;
        }
        ModelSave::Unpin => {
            if cfg.default_model.as_deref() != Some(id) {
                return Err(input("pinned model changed during selection").into());
            }
            cfg.default_model = None;
        }
        ModelSave::Temporary => return Ok(()),
        ModelSave::Remember => {}
    }
    if cfg.default_model.is_none() {
        cfg.last_model = Some(id.into());
    }
    Ok(())
}

impl Setup {
    // A memory-only launch has no disk binding. Keep it only while the
    // original connection is still unambiguous; never follow a replacement.
    pub(super) fn temporary_route(&self, cfg: &Config) -> Option<Route> {
        if !self.temporary_model {
            return None;
        }
        let (p, m) = (&self.model.provider.0, &self.model.model.0);
        let route = custom_model(cfg, p, m).ok()?;
        (self.cfg.route(p, m).as_ref() == Some(&route)).then_some(route)
    }

    pub(super) fn meta(&self, cfg: &Config, route: Option<&Route>) -> ModelMeta {
        let window = route.and_then(Route::effective_context_window);
        ModelMeta {
            context_window: profile::context_window(
                self.opts.tuning.context_window,
                window,
                &cfg.compaction,
            ),
            default_effort: route.and_then(|r| r.default_effort),
            efforts: route.map(Route::efforts),
            fast: route.is_some_and(Route::default_fast),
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
}

impl Host<'_> {
    pub(super) fn accepted_route(&self, model: &ModelRef, summary: bool) -> Option<Route> {
        self.scope
            .borrow()
            .current()
            .route(&model.provider.0, &model.model.0, summary)
    }

    pub(super) fn binding(&self, cfg: &Config, provider: &str, model: &str) -> Option<Route> {
        cfg.bound_route(provider, model).or_else(|| {
            self.setup
                .temporary_route(cfg)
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

    pub(super) fn peer_meta(&self, cfg: &Config, peer: &AcpProvider, id: &str) -> ModelMeta {
        let catalog = self.setup.opts.live.catalog(&self.setup.home, peer);
        peer::meta(cfg, id, catalog.as_deref())
    }

    fn remember_peer(
        &self,
        peer: &AcpProvider,
        id: &str,
        save: ModelSave,
        before: Option<Effort>,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                if peer::provider(cfg, &peer.id).as_ref() != Some(peer)
                    || cfg.acp_effort(id) != before
                {
                    return Err(input("ACP model settings changed; /reload before saving").into());
                }
                remember_id(cfg, id, save)?;
                cfg.set_acp_effort(id, effort);
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        self.scope.borrow_mut().save_acp_effort(id, effort);
        Ok(())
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
                    remember_id(cfg, &id, options.save)?;
                }
                cfg.update_route(selected.clone());
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().saved_preferences(&selected);
        Ok(())
    }

    fn resolve_route(
        &self,
        id: &str,
        options: ion_ui::ModelOptions,
    ) -> std::result::Result<Resolved, String> {
        let ion_ui::ModelOptions { save, fast, .. } = options;
        let cfg = self.load_config().map_err(|e| e.to_string())?;
        let (p, m) = id.split_once('/').ok_or("Expected provider/model")?;
        let mut persist = save != ModelSave::Temporary;
        let (backend, meta, env, choice) = if let Some(route) = self.route_in(&cfg, p, m) {
            self.scope.borrow().observe(&cfg, Some(&route));
            let binding =
                ModelBinding::resolve(&self.setup.home, &route, fast, Credentials::Current)
                    .map_err(|e| e.to_string())?;
            let mut meta = self.setup.meta(&cfg, Some(&route));
            meta.fast = binding.fast;
            // A discovered endpoint must be resolvable on resume without rediscovery.
            persist |= self.binding(&cfg, p, m).as_ref() != Some(&route);
            let (client, model) = binding.client;
            (
                (ion_agent::ExecutionBackend::Model(client), model),
                meta,
                binding.env,
                Choice::Model(route),
            )
        } else if let Some(peer) = peer::provider(&cfg, p) {
            if fast == Some(true) {
                return Err("Fast mode is unavailable".into());
            }
            let meta = self.peer_meta(&cfg, &peer, id);
            let backend =
                peer::backend(&self.setup.opts, &peer, &self.scope.borrow().current().env)
                    .map_err(|e| e.to_string())?;
            let model = ModelRef {
                provider: ion_ai::ProviderId(p.into()),
                model: ion_ai::ModelId(m.into()),
            };
            ((backend, model), meta, None, Choice::Agent(peer))
        } else if p == ion_harness::routes::UNCONFIGURED_PROVIDER {
            let (client, model) = super::unavailable_route(None);
            persist = false;
            (
                (ion_agent::ExecutionBackend::Model(client), model),
                ModelMeta::default(),
                None,
                Choice::Unconfigured,
            )
        } else {
            return Err(format!("unknown route {id}; configure it with ion use"));
        };
        Ok(Resolved {
            cfg,
            backend,
            meta,
            choice,
            env,
            persist,
        })
    }

    fn remember_choice(
        &self,
        choice: Choice,
        id: &str,
        options: ion_ui::ModelOptions,
        meta: ModelMeta,
    ) -> std::result::Result<(), String> {
        match choice {
            Choice::Model(route) => self.remember(route, options),
            Choice::Agent(peer) => self.remember_peer(
                &peer,
                id,
                options.save,
                meta.default_effort,
                options.effort.or(meta.default_effort),
            ),
            Choice::Unconfigured => Ok(()),
        }
    }

    pub(super) async fn start_handoff(
        &self,
        current: &Session,
        target: &ion_ui::Destination,
        excerpt: Option<String>,
    ) -> Result<ion_ui::Task<Self>> {
        let settings = current.settings().await?;
        let resolved = self
            .resolve_route(&target.id, target.options)
            .map_err(input)?;
        if resolved.owner() != target.owner.as_deref() {
            return Err(input("Execution owner changed; choose a model again").into());
        }
        let Resolved {
            cfg,
            backend: (backend, model),
            meta,
            choice,
            persist,
            ..
        } = resolved;
        let mut setup = self.setup.clone();
        setup.backend = backend;
        setup.model = model;
        setup.opts.tuning = self.tuning.borrow().clone();
        setup.opts.effort = meta.resolve_effort(target.options.effort).map_err(input)?;
        // A handoff changes conversation ownership, not the checkout. Even a
        // --worktree launch must keep uncommitted edits and the exact subdirectory.
        setup.opts.worktree = Some(false);
        let scope = self.scope.borrow().for_session(cfg, choice.route());
        setup.env = scope.current().env.clone();
        setup.cfg = scope.current().cfg.clone();
        setup.opts.prepare_compaction(
            &setup.cfg.compaction,
            meta.context_window,
            setup.routes(true),
        )?;
        let open = crate::setup::Open {
            cwd: Some(settings.cwd),
            target: if self.cli.no_session {
                crate::setup::Target::Memory
            } else {
                crate::setup::Target::New(None)
            },
        };
        let (session, workspace) = setup.open_scoped(open, &scope).await?;
        let host = Self::new(self.setup, scope, self.cli, workspace);
        host.tuning.replace(setup.opts.tuning);
        host.prefs.set(self.prefs.get());
        let mut task = ion_ui::Task::new(session, host);
        if let Err(err) = task.session.begin_conversation(excerpt).await {
            return crate::with_cleanup(
                Err(err.into()),
                task.close(ion_agent::CloseMode::Drain)
                    .await
                    .map_err(Into::into),
            );
        }
        if persist
            && let Err(err) = task
                .host
                .remember_choice(choice, &target.id, target.options, meta)
        {
            task.notice = Some(format!(
                "Switched, but could not save model preferences: {err}"
            ));
        }
        Ok(task)
    }

    pub(super) async fn switch_route(
        &self,
        session: &Session,
        id: &str,
        options: ion_ui::ModelOptions,
    ) -> std::result::Result<(ModelSwitch, Option<String>), String> {
        let ion_ui::ModelOptions { effort, save, .. } = options;
        let resolved = self.resolve_route(id, options)?;
        // Revalidate even if config changed after the picker or cycle was built.
        let active = session.settings().await.map_err(|e| e.to_string())?;
        if resolved.owner() != active.peer_id.as_deref()
            && (save == ModelSave::Temporary
                || session
                    .handoff_excerpt()
                    .await
                    .map_err(|e| e.to_string())?
                    .is_some())
        {
            return Err("Execution owner changed; choose a model explicitly".into());
        }
        let Resolved {
            cfg,
            backend,
            meta,
            choice,
            env,
            persist,
        } = resolved;
        let (tools, next) = self
            .prepare_tools(session, cfg, choice.route())
            .map_err(|e| e.to_string())?;
        let selected = ModelSwitch::apply(session, backend, meta, effort, tools).await;
        let retired = self
            .retire(next, selected.is_ok())
            .await
            .map_err(|e| e.to_string());
        let mut selected = selected.map_err(|err| match &retired {
            Ok(()) => err,
            Err(cleanup) => format!("{err}; closing unused tools: {cleanup}"),
        })?;
        if persist {
            let remembered = self.remember_choice(choice, id, options, meta);
            match remembered {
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
        Ok((selected, env))
    }

    pub(super) async fn save_effort(
        &self,
        session: &Session,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> std::result::Result<(), String> {
        let (provider, id) = (&model.provider.0, &model.model.0);
        let cfg = self.scope.borrow().current().cfg.clone();
        if let Some(peer) = peer::provider(&cfg, provider) {
            let key = route_id(model);
            let meta = self.peer_meta(&cfg, &peer, &key);
            if effort.is_some_and(|e| meta.efforts.is_some_and(|levels| !levels.contains(e))) {
                return Err("Unsupported ACP thinking level".into());
            }
            return self.remember_peer(
                &peer,
                &key,
                ModelSave::Temporary,
                meta.default_effort,
                effort,
            );
        }
        let accepted = self
            .accepted_route(model, false)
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
