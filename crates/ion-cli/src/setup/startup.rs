use std::sync::Arc;

use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, IonHome, Provider, Route, default_model},
};
use ion_runtime::ModelProvider;
use ion_wire::{ModelRef, WireError};

use super::{
    build_provider, model_ref, qualified_route,
    reopen::{Binding, route_id},
    select,
};
use crate::Result;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Headless,
    Terminal,
    SettleOperator,
}

pub(super) struct Selection {
    pub selected: Option<(Route, Arc<dyn ModelProvider>)>,
    pub notice: Option<String>,
    pub unavailable: Option<ModelRef>,
}

pub(super) fn resolve(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
    binding: Option<&Binding>,
    mode: Mode,
) -> Result<Selection> {
    let binding = binding.filter(|b| b.wins(model));
    let route = match binding {
        Some(binding) => {
            let saved = binding.model();
            qualified_route(cfg, &saved.provider.0, &saved.model.0)
        }
        None => select(cfg, model),
    };
    let unavailable = binding
        .map(|b| b.model().clone())
        .or_else(|| route.as_ref().ok().cloned().map(model_ref));
    let err = match route.and_then(|route| {
        let client = build_provider(home, &route)?;
        Ok(Selection {
            selected: Some((route, client)),
            notice: None,
            unavailable: None,
        })
    }) {
        Ok(selected) => return Ok(selected),
        Err(err) => err,
    };
    if mode == Mode::SettleOperator && (unavailable.is_some() || model.is_none()) {
        return Ok(Selection {
            selected: None,
            notice: None,
            unavailable,
        });
    }
    if mode == Mode::Headless || (model.is_some() && binding.is_none()) {
        return Err(err);
    }
    if let status @ AuthStatus::UnsafeStorage(_) = AuthStore::new(home.clone()).status() {
        return Err(WireError::Auth(status.label()).into());
    }
    if let Some(binding) = binding {
        let model = binding.model();
        return Ok(Selection {
            selected: None,
            notice: Some(match binding {
                Binding::Required(_) => paused_notice(model),
                Binding::Previous(_) => format!(
                    "Saved model {} unavailable; run /login or /model: {err}",
                    route_id(model)
                ),
            }),
            unavailable: Some(model.clone()),
        });
    }
    if let Some(route) = &cfg.active {
        return Ok(Selection {
            selected: None,
            unavailable: Some(model_ref(route.clone())),
            notice: Some(format!(
                "Active route {}/{} unavailable; run /login or /model: {err}",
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
                unavailable: None,
            });
        }
    }
    Ok(Selection {
        selected: None,
        notice: None,
        unavailable: None,
    })
}

pub(super) fn paused_notice(model: &ModelRef) -> String {
    format!(
        "Paused turn requires {}; run /login to recover or /new",
        route_id(model)
    )
}
