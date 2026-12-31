//! Rebind only the affected accepted routes after credentials change.
//! Never adopt a new endpoint from an unrelated on-disk configuration edit.
use super::{Host, models};
use crate::setup::reopen::route_id;
use ion_agent::{RuntimeError, Session};
use ion_harness::config::{Credentials, default_model};
use ion_harness::routes::{ModelBinding, UNCONFIGURED_PROVIDER, unavailable_route};
use ion_ui::{CredentialChange, ModelOptions};

impl Host<'_> {
    fn default_model_for(&self, provider: &str) -> Option<String> {
        if let Some(model) = default_model(provider) {
            return Some(format!("{provider}/{model}"));
        }
        let cfg = self.load_config().ok()?;
        cfg.active()
            .filter(|r| r.provider == provider)
            .or_else(|| cfg.routes().find(|r| r.provider == provider))
            .as_ref()
            .map(models::route_key)
    }

    pub(super) async fn rebind(
        &self,
        session: &Session,
        provider: &str,
        change: CredentialChange,
        mut msg: String,
    ) -> Result<String, RuntimeError> {
        let s = session.settings().await?;
        let logout = change == CredentialChange::Logout;
        let credentials = if logout {
            Credentials::EnvironmentOnly
        } else {
            Credentials::Current
        };
        let unconfigured = s.model.provider.0 == UNCONFIGURED_PROVIDER;
        let refresh_active = s.model.provider.0 == provider;
        let mut active = None;
        let mut search = None;
        let mut summarizer = None;
        for (model, summary) in s
            .compaction_model
            .into_iter()
            .map(|m| (m, true))
            .chain(std::iter::once((s.model, false)))
            .filter(|(m, _)| m.provider.0 == provider)
        {
            let id = route_id(&model);
            let label = if summary {
                "Compaction model"
            } else {
                "Active model"
            };
            let binding = self
                .accepted_route(&model, summary)
                .ok_or_else(|| format!("unknown route {id}"))
                .and_then(|route| {
                    ModelBinding::resolve(&self.setup.home, &route, None, credentials)
                        .map_err(|err| err.to_string())
                });
            let route = match binding {
                Ok(binding) => {
                    msg = match binding.env {
                        Some(env) if logout && summary => {
                            format!("{label} still using {env} · {msg}")
                        }
                        Some(env) if logout => format!("Still using {env} · {msg}"),
                        Some(env) => format!("{msg} · {env} overrides the saved key"),
                        None => format!("{msg} · {label} {id} reloaded"),
                    };
                    if !summary {
                        search = binding.search;
                    }
                    binding.client
                }
                Err(err) => {
                    msg = match (summary, refresh_active, logout) {
                        (true, true, _) => format!("{msg} · Compaction model unavailable"),
                        (true, false, _) => format!("{label} {id} unavailable · {msg}"),
                        (false, _, true) => format!("{msg} · No model configured"),
                        _ => {
                            format!("{msg} · {label} {id} unavailable: {err} · No model configured")
                        }
                    };
                    unavailable_route(Some(model))
                }
            };
            if summary {
                summarizer = Some(route);
            } else {
                active = Some(route);
            }
        }
        super::verify_activation(
            session,
            active.as_ref().map(|(p, _)| p),
            summarizer.as_ref().map(|(p, _)| p),
        )
        .await?;
        let mut models = self.scope.borrow().current().web.models().clone();
        if models.refresh(provider, search, credentials) {
            let (settings, web, update) = {
                let scope = self.scope.borrow();
                let current = scope.current();
                let settings = current.cfg.search.clone();
                let web = current.web.with_search(&settings, models);
                let update = self.search_update(&current.cfg, &web, vec![])?;
                (settings, web, update)
            };
            session
                .refresh_providers_with_tools(active, summarizer, Some(update))
                .await?;
            self.scope.borrow_mut().set_search(settings, web);
        } else {
            session.refresh_providers(active, summarizer).await?;
        }
        if !logout
            && unconfigured
            && session.passive_authority().await?.is_none()
            && let Some(id) = self.default_model_for(provider)
        {
            let switched = self
                .switch_route(
                    session,
                    &ion_ui::Destination {
                        connection: None,
                        id: id.clone(),
                        owner: None,
                        options: ModelOptions {
                            save: ion_ui::ModelSave::Remember,
                            ..Default::default()
                        },
                    },
                )
                .await;
            match switched {
                Err(err) => msg = format!("{msg} · {err}"),
                Ok((selected, env)) => {
                    let notice = selected
                        .switch_warning(&id)
                        .unwrap_or_else(|| format!("selected {id}"));
                    msg = format!("{msg} · {notice}");
                    if let Some(env) = env {
                        msg = format!("{msg} · {env} overrides the saved key");
                    }
                }
            }
        }
        Ok(msg)
    }
}
