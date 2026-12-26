//! Rebind only the affected accepted routes after credentials change.
//! Never adopt a new endpoint from an unrelated on-disk configuration edit.
use super::{Host, models};
use crate::setup::reopen::route_id;
use ion_agent::{RuntimeError, Session};
use ion_harness::config::{Route, default_model};
use ion_harness::routes::{UNCONFIGURED_PROVIDER, unavailable_route};
use ion_ui::{CredentialChange, ModelOptions};

impl Host<'_> {
    fn default_model_for(&self, provider: &str) -> Option<String> {
        if let Some(model) = default_model(provider) {
            return Some(format!("{provider}/{model}"));
        }
        let cfg = self.setup.home.load().ok()?;
        cfg.active()
            .filter(|r| r.provider == provider)
            .or_else(|| cfg.routes().find(|r| r.provider == provider))
            .as_ref()
            .map(models::route_key)
    }

    fn override_env(&self, route: &Route) -> Result<Option<String>, String> {
        Ok(self
            .setup
            .home
            .route_credential(route)
            .map_err(|err| err.to_string())?
            .filter(|c| c.present)
            .map(|c| c.env))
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
        let unconfigured = s.model.provider.0 == UNCONFIGURED_PROVIDER;
        let refresh_active = s.model.provider.0 == provider;
        let mut active = None;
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
                .route(&id, summary)
                .ok_or_else(|| format!("unknown route {id}"))
                .and_then(|route| {
                    let env = self.override_env(&route);
                    // Don't construct a replacement from stored credentials on logout.
                    if logout && env.as_ref().map_err(Clone::clone)?.is_none() {
                        return Err("credentials removed".into());
                    }
                    self.client(&route).map(|client| (client, env))
                });
            let route = match binding {
                Ok((route, env)) => {
                    msg = match env {
                        Ok(Some(env)) if logout && summary => {
                            format!("{label} still using {env} · {msg}")
                        }
                        Ok(Some(env)) if logout => format!("Still using {env} · {msg}"),
                        Ok(Some(env)) => format!("{msg} · {env} overrides the saved key"),
                        Ok(None) => format!("{msg} · {label} {id} reloaded"),
                        Err(err) => format!("{msg} · Could not check credential source: {err}"),
                    };
                    route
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
        if active.is_some() || summarizer.is_some() {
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
                    &id,
                    ModelOptions {
                        save: ion_ui::ModelSave::Remember,
                        ..Default::default()
                    },
                )
                .await
                .and_then(|selected| selected.check_saved(&id, true));
            match switched {
                Err(err) => msg = format!("{msg} · {err}"),
                Ok(()) => {
                    msg = format!("{msg} · selected {id}");
                    if let Some(route) = self.route(&id, false) {
                        match self.override_env(&route) {
                            Ok(Some(env)) => msg = format!("{msg} · {env} overrides the saved key"),
                            Err(err) => {
                                msg = format!("{msg} · Could not check credential source: {err}")
                            }
                            Ok(None) => {}
                        }
                    }
                }
            }
        }
        Ok(msg)
    }
}
