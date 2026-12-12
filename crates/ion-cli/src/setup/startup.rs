use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, IonHome, Provider, Route, default_model},
};
use ion_tui::{ModelRoute, unavailable_route};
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
    pub route: Option<Route>,
    pub provider: ModelRoute,
    pub notice: Option<String>,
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
    // Keep the selected route's policy even if building its client fails.
    let (route, err) = match route {
        Ok(route) => match build_provider(home, &route) {
            Ok(client) => {
                return Ok(Selection {
                    provider: (client, model_ref(&route)),
                    route: Some(route),
                    notice: None,
                });
            }
            Err(err) => (Some(route), err),
        },
        Err(err) => (None, err),
    };
    let unavailable = binding
        .map(|b| b.model().clone())
        .or_else(|| route.as_ref().map(model_ref));
    if mode == Mode::SettleOperator && (unavailable.is_some() || model.is_none()) {
        return Ok(Selection {
            provider: unavailable_route(unavailable),
            route,
            notice: None,
        });
    }
    if mode == Mode::Headless || (model.is_some() && binding.is_none()) {
        return Err(err);
    }
    if let status @ AuthStatus::UnsafeStorage(_) = AuthStore::new(home.clone()).status() {
        return Err(WireError::Auth(status.label()).into());
    }
    if let Some(saved) = unavailable {
        let notice = match binding {
            Some(Binding::Required(_)) => paused_notice(&saved),
            Some(Binding::Previous(_)) => format!(
                "Saved model {} unavailable; run /login or /model: {err}",
                route_id(&saved)
            ),
            None => format!(
                "Active route {} unavailable; run /login or /model: {err}",
                route_id(&saved)
            ),
        };
        return Ok(Selection {
            provider: unavailable_route(Some(saved)),
            route,
            notice: Some(notice),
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
                provider: (client, model_ref(&route)),
                route: Some(route),
                notice: Some(notice),
            });
        }
    }
    Ok(Selection {
        provider: unavailable_route(None),
        route: None,
        notice: None,
    })
}

pub(super) fn paused_notice(model: &ModelRef) -> String {
    format!(
        "Paused turn requires {}; run /login to recover or /new",
        route_id(model)
    )
}

#[test]
fn unavailable_active_route_keeps_its_policy_instead_of_switching() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = IonHome::new(dir.path().join("ion"));
    let mut route = Provider::find("openai")
        .ok_or("missing built-in")?
        .route("fixture");
    route.api_key_env = Some("ION_TEST_MISSING_ROUTE_KEY".into());
    route.context_window = Some(123_456);
    let cfg = Config {
        active: Some(route.clone()),
        ..Config::default()
    };
    let selected = resolve(&home, &cfg, None, None, Mode::Terminal)?;
    assert_eq!(selected.provider.1, model_ref(&route));
    assert_eq!(
        selected.route.and_then(|r| r.context_window),
        route.context_window
    );
    assert!(selected.notice.is_some());
    assert!(resolve(&home, &cfg, None, None, Mode::Headless).is_err());
    Ok(())
}
