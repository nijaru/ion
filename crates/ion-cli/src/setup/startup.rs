use std::sync::Arc;

use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, IonHome, Provider, Route, default_model},
};
use ion_runtime::ModelProvider;
use ion_wire::{ModelRef, WireError};

use super::{build_provider, reopen::route_id, select};
use crate::Result;

pub(super) struct Selection {
    pub selected: Option<(Route, Arc<dyn ModelProvider>)>,
    pub notice: Option<String>,
}

pub(super) fn resolve(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
    paused: Option<&ModelRef>,
    interactive: bool,
) -> Result<Selection> {
    if model.is_none()
        && let Some(paused) = paused
        && let Ok(route) = select(cfg, Some(&route_id(paused)))
        && let Ok(client) = build_provider(home, &route)
    {
        return Ok(Selection {
            selected: Some((route, client)),
            notice: None,
        });
    }
    let err = match select(cfg, model).and_then(|route| {
        let client = build_provider(home, &route)?;
        Ok(Selection {
            selected: Some((route, client)),
            notice: None,
        })
    }) {
        Ok(selected) => return Ok(selected),
        Err(err) => err,
    };
    if !interactive || model.is_some() {
        return Err(err);
    }
    if let status @ AuthStatus::UnsafeStorage(_) = AuthStore::new(home.clone()).status() {
        return Err(WireError::Auth(status.label()).into());
    }

    if let Some(route) = &cfg.active {
        return Ok(Selection {
            selected: None,
            notice: Some(format!(
                "Active route {}/{} unavailable; run /login or /model",
                route.provider, route.model
            )),
        });
    }

    let defaults = [CODEX_PROVIDER_ID, "anthropic", "openai", "google"]
        .into_iter()
        .filter_map(|id| Some(Provider::find(id)?.route(default_model(id)?)));
    for route in cfg.routes.iter().cloned().chain(defaults) {
        if let Ok(client) = build_provider(home, &route) {
            let notice = format!(
                "Using {}/{} (use /model to switch)",
                route.provider, route.model
            );
            return Ok(Selection {
                selected: Some((route, client)),
                notice: Some(notice),
            });
        }
    }
    Ok(Selection {
        selected: None,
        notice: None,
    })
}
