use std::sync::Arc;

use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, IonHome, Provider, Route, default_model},
};
use ion_runtime::ModelProvider;
use ion_wire::WireError;

use super::{UnconfiguredProvider, build_provider, select};
use crate::Result;

pub(super) struct Selection {
    pub route: Option<Route>,
    pub client: Arc<dyn ModelProvider>,
    pub notice: Option<String>,
}

pub(super) fn resolve(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
    interactive: bool,
) -> Result<Selection> {
    let err = match select(cfg, model).and_then(|route| {
        let client = build_provider(home, &route)?;
        Ok(Selection {
            route: Some(route),
            client,
            notice: None,
        })
    }) {
        Ok(selected) => return Ok(selected),
        Err(err) => err,
    };
    if !interactive || model.is_some() || !can_onboard(err.as_ref()) {
        return Err(err);
    }
    if let status @ AuthStatus::UnsafeStorage(_) = AuthStore::new(home.clone()).status() {
        return Err(WireError::Auth(status.label().into()).into());
    }

    let defaults = [CODEX_PROVIDER_ID, "anthropic", "openai", "google"]
        .into_iter()
        .filter_map(|id| Some(Provider::find(id)?.route(default_model(id)?)));
    for route in cfg.routes.iter().cloned().chain(defaults) {
        if let Ok(client) = build_provider(home, &route) {
            let prefix = if cfg.active.is_some() {
                "Active route unavailable; using"
            } else {
                "Using"
            };
            let notice = format!(
                "{prefix} {}/{} (use /model to switch)",
                route.provider, route.model
            );
            return Ok(Selection {
                route: Some(route),
                client,
                notice: Some(notice),
            });
        }
    }
    Ok(Selection {
        route: None,
        client: Arc::new(UnconfiguredProvider),
        notice: None,
    })
}

fn can_onboard(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<ConfigError>(),
        Some(ConfigError::NoRoute | ConfigError::Credential(_))
    ) || matches!(err.downcast_ref::<WireError>(), Some(WireError::Auth(msg))
        if msg == AuthStatus::SignedOut.label()
            || msg == AuthStatus::ReLoginRequired(String::new()).label())
}
