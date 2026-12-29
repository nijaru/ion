use super::{Host, Setup};
use crate::{
    Result,
    setup::{
        input, peer,
        prepare::{Request, Resolved, Selection, Source},
        reopen::route_id,
        routes::custom_model,
    },
};
use ion_agent::Session;
use ion_ai::{Effort, ModelRef};
use ion_harness::config::{AcpProvider, Config, Credentials, Route};
use ion_harness::routes::{ModelBinding, check_effort};
use ion_ui::{ModelMeta, ModelSave, ModelSwitch};

struct Picked {
    resolved: Resolved,
    save: Option<Source>,
    env: Option<String>,
}

fn remember_id(cfg: &mut Config, id: &str, save: ModelSave) {
    if save == ModelSave::Remember && cfg.default_model.is_none() {
        cfg.last_model = Some(id.into());
    }
}

pub(super) enum Preference {
    Thinking(Option<Effort>),
    Speed(bool),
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

    pub(super) fn pin_model(
        &self,
        id: &str,
        before: Option<&str>,
    ) -> std::result::Result<(), String> {
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                if cfg.default_model.as_deref() != before {
                    return Err(input("Pinned model changed; reopen /model").into());
                }
                if before == Some(id) {
                    cfg.default_model = None;
                    return Ok(());
                }
                let (p, m) = id
                    .split_once('/')
                    .ok_or_else(|| input("Expected provider/model"))?;
                // A discovered connection must be resolvable at the next launch.
                if let Some(route) = self.route_in(cfg, p, m) {
                    cfg.update_route(route);
                } else if peer::provider(cfg, p).is_none() {
                    return Err(input(format!("Unknown route {id}")).into());
                }
                // Pinning is not a selection. Keep the previous last_model
                // so removing this pin restores the previous startup choice.
                cfg.default_model = Some(id.into());
                Ok(())
            })
            .map_err(|e| e.to_string())
    }

    fn remember_peer(
        &self,
        peer: &AcpProvider,
        id: &str,
        save: ModelSave,
        meta: ModelMeta,
        effort: Option<Effort>,
    ) -> std::result::Result<Option<Effort>, String> {
        let saved = match effort {
            Some(level) if !meta.efforts.is_some_and(|levels| levels.contains(level)) => {
                // An explicit /model suffix may be tried live without
                // turning it into the default for future conversations.
                if save != ModelSave::Remember {
                    return Err(format!(
                        "Peer has not confirmed thinking level {}",
                        level.label()
                    ));
                }
                meta.default_effort
            }
            _ => effort,
        };
        self.setup
            .home
            .update_config(|cfg| -> Result<()> {
                if peer::provider(cfg, &peer.id).as_ref() != Some(peer)
                    || cfg.acp_effort(id) != meta.default_effort
                {
                    return Err(input("ACP model settings changed; /reload before saving").into());
                }
                remember_id(cfg, id, save);
                if saved != meta.default_effort {
                    cfg.set_acp_effort(id, saved);
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        self.scope.borrow_mut().save_acp_effort(id, saved);
        Ok(saved)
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
                    selected.default_effort = options.effort.flatten().or(selected.default_effort);
                    if let Some(fast) = options.fast {
                        selected.fast = fast;
                    }
                    let id = format!("{}/{}", selected.provider, selected.model);
                    remember_id(cfg, &id, options.save);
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
    ) -> std::result::Result<Picked, String> {
        let ion_ui::ModelOptions {
            save,
            fast,
            effort,
            expected_owner: _,
        } = options;
        let cfg = self.load_config().map_err(|e| e.to_string())?;
        let (p, m) = id.split_once('/').ok_or("Expected provider/model")?;
        let mut persist = save != ModelSave::Temporary;
        let (selection, fast, env) = if let Some(route) = self.route_in(&cfg, p, m) {
            self.scope.borrow().observe(&cfg, Some(&route));
            let binding =
                ModelBinding::resolve(&self.setup.home, &route, fast, Credentials::Current)
                    .map_err(|e| e.to_string())?;
            let (fast, env) = (binding.fast, binding.env.clone());
            // A discovered endpoint must be resolvable on resume without rediscovery.
            persist |= self.binding(&cfg, p, m).as_ref() != Some(&route);
            (
                Selection::native(binding, Some(route), None, None),
                fast,
                env,
            )
        } else if let Some(peer) = peer::provider(&cfg, p) {
            if fast == Some(true) {
                return Err("Fast mode is unavailable".into());
            }
            let model = ModelRef {
                provider: ion_ai::ProviderId(p.into()),
                model: ion_ai::ModelId(m.into()),
            };
            (Selection::agent(peer, model, None), false, None)
        } else if p == ion_harness::routes::UNCONFIGURED_PROVIDER {
            persist = false;
            (
                Selection::native(ModelBinding::unavailable(None), None, None, None),
                false,
                None,
            )
        } else {
            return Err(format!("unknown route {id}; configure it with ion use"));
        };
        let resolved = self
            .prepare(&selection, cfg, Request::Select { effort, fast })
            .map_err(|e| e.to_string())?;
        Ok(Picked {
            resolved,
            save: persist.then_some(selection.source),
            env,
        })
    }

    fn remember_choice(
        &self,
        choice: Source,
        id: &str,
        options: ion_ui::ModelOptions,
        meta: ModelMeta,
    ) -> std::result::Result<Option<Effort>, String> {
        let effort = options.effort.flatten().or(meta.default_effort);
        match choice {
            Source::Native(_, Some(route)) => self.remember(route, options).map(|()| effort),
            Source::Agent(peer) => self.remember_peer(&peer, id, options.save, meta, effort),
            Source::Native(_, None) => Ok(None),
        }
    }

    pub(super) async fn start_handoff(
        &self,
        current: &Session,
        target: &ion_ui::Destination,
        excerpt: Option<String>,
    ) -> Result<ion_ui::Task<Self>> {
        let settings = current.settings().await?;
        let Picked { resolved, save, .. } = self
            .resolve_route(&target.id, target.options.clone())
            .map_err(input)?;
        if resolved.owner() != target.owner.as_deref() {
            return Err(input("Execution owner changed; choose a model again").into());
        }
        let meta = resolved.meta;
        let mut setup = self.session_setup(resolved)?;
        // A handoff changes conversation ownership, not the checkout. Even a
        // --worktree launch must keep uncommitted edits and the exact subdirectory.
        setup.opts.worktree = Some(false);
        let open = crate::setup::Open {
            cwd: Some(settings.cwd),
            target: if self.cli.no_session {
                crate::setup::Target::Memory
            } else {
                crate::setup::Target::New(None)
            },
        };
        let mut task = self.open_prepared(setup, open).await?;
        if let Err(err) = task.session.begin_conversation(excerpt).await {
            return crate::with_cleanup(
                Err(err.into()),
                task.close(ion_agent::CloseMode::Drain)
                    .await
                    .map_err(Into::into),
            );
        }
        if let Some(choice) = save
            && let Err(err) =
                task.host
                    .remember_choice(choice, &target.id, target.options.clone(), meta)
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
        let save = options.save;
        let expected_owner = options.expected_owner.clone();
        let Picked {
            resolved,
            save: persist,
            env,
        } = self.resolve_route(id, options.clone())?;
        // Revalidate even if config changed after the picker, cycle or owner check.
        if let Some(expected) = expected_owner.as_ref()
            && resolved.owner() != expected.as_deref()
        {
            return Err("Model ownership changed on disk; reopen /model".into());
        }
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
        let (tools, next) = self
            .prepare_tools(session, resolved.cfg, &resolved.model, resolved.search)
            .map_err(|e| e.to_string())?;
        let meta = resolved.meta;
        let selected = ModelSwitch::apply_resolved(
            session,
            (resolved.backend, resolved.model),
            meta,
            resolved.effort,
            tools,
        )
        .await;
        let retired = self
            .retire(next, selected.is_ok())
            .await
            .map_err(|e| e.to_string());
        let mut selected = selected.map_err(|err| match &retired {
            Ok(()) => err,
            Err(cleanup) => format!("{err}; closing unused tools: {cleanup}"),
        })?;
        if let Some(choice) = persist {
            let remembered = self.remember_choice(choice, id, options, meta);
            match remembered {
                Ok(saved_effort) => {
                    if save != ModelSave::Temporary {
                        selected.meta.default_effort = saved_effort;
                        if selected.meta.default_fast.is_some() {
                            selected.meta.default_fast = Some(selected.meta.fast);
                        }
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

    pub(super) async fn save_preference(
        &self,
        session: &Session,
        model: &ModelRef,
        preference: Preference,
    ) -> std::result::Result<(), String> {
        let (provider, id) = (&model.provider.0, &model.model.0);
        let cfg = self.scope.borrow().current().cfg.clone();
        if let Some(peer) = peer::provider(&cfg, provider) {
            let Preference::Thinking(effort) = preference else {
                return Err("Speed tiers are unavailable".into());
            };
            let key = route_id(model);
            let meta = self.peer_meta(&cfg, &peer, &key);
            return self
                .remember_peer(&peer, &key, ModelSave::Temporary, meta, effort)
                .map(|_| ());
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
                    || match preference {
                        Preference::Thinking(effort) => {
                            route.default_effort != accepted.default_effort
                                && route.default_effort != effort
                        }
                        Preference::Speed(fast) => {
                            route.fast != accepted.fast && route.fast != fast
                        }
                    }
                {
                    return Err(input("Model settings changed; /reload before saving").into());
                }
                match preference {
                    Preference::Thinking(effort) => {
                        check_effort(Some(&route), effort)?;
                        route.default_effort = effort;
                    }
                    Preference::Speed(fast) if route.supports_priority() => route.fast = fast,
                    Preference::Speed(_) => return Err(input("Speed tiers are unavailable").into()),
                }
                cfg.update_route(route.clone());
                Ok(route)
            })
            .map_err(|err| err.to_string())?;
        self.scope.borrow_mut().saved_preferences(&saved);
        self.refresh_subagent(session)
            .await
            .map_err(|err| format!("Model preference saved, but {err}"))
    }
}
