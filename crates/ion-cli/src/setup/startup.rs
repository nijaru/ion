use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, IonHome, PROVIDERS, Route, default_model},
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
    pub effort: Option<ion_wire::Effort>,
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
            qualified_route(cfg, &saved.provider.0, &saved.model.0).map(|r| (r, None))
        }
        None => select(cfg, model),
    };
    // Keep the selected route's policy even if building its client fails.
    let (route, effort, err) = match route {
        Ok((route, effort)) => match build_provider(home, &route) {
            Ok(client) => {
                return Ok(Selection {
                    provider: (client, model_ref(&route)),
                    route: Some(route),
                    effort,
                    notice: None,
                });
            }
            Err(err) => (Some(route), effort, err),
        },
        Err(err) => (None, None, err),
    };
    let unavailable = binding
        .map(|b| b.model().clone())
        .or_else(|| route.as_ref().map(model_ref));
    if mode == Mode::SettleOperator && (unavailable.is_some() || model.is_none()) {
        return Ok(Selection {
            provider: unavailable_route(unavailable),
            effort,
            route,
            notice: None,
        });
    }
    if mode != Mode::Terminal {
        return Err(err);
    }
    let status = AuthStore::new(home.clone()).status();
    if matches!(status, AuthStatus::UnsafeStorage(_)) {
        return Err(WireError::Auth(status.label()).into());
    }
    let missing_auth = matches!(
        err.downcast_ref::<ConfigError>(),
        Some(ConfigError::Credential(_))
    ) || (matches!(err.downcast_ref::<WireError>(), Some(WireError::Auth(_)))
        && route
            .as_ref()
            .is_some_and(|r| r.provider == CODEX_PROVIDER_ID)
        && !status.is_usable());
    if model.is_some() && binding.is_none() && !missing_auth {
        return Err(err);
    }
    if let Some(saved) = unavailable {
        let notice = match binding {
            Some(Binding::Required(_)) => paused_notice(&saved),
            Some(Binding::Previous(_)) => format!(
                "Saved model {} unavailable; run /login or /model (Ctrl+L): {err}",
                route_id(&saved)
            ),
            None => format!(
                "Active route {} unavailable; run /login or /model (Ctrl+L): {err}",
                route_id(&saved)
            ),
        };
        return Ok(Selection {
            provider: unavailable_route(Some(saved)),
            effort,
            route,
            notice: Some(notice),
        });
    }

    let mut providers = PROVIDERS;
    providers.sort_by_key(|p| match p.id {
        CODEX_PROVIDER_ID => 0,
        "anthropic" => 1,
        _ => 2,
    });
    let defaults = providers.into_iter().filter_map(|p| {
        let id = p.id;
        let model = default_model(id)?;
        // A failed saved binding must not be retried with catalog credentials.
        if cfg.route(id, model).is_some() {
            return None;
        }
        Some(p.route(model))
    });
    for route in cfg.routes.iter().cloned().chain(defaults) {
        if let Ok(client) = build_provider(home, &route) {
            let notice = format!(
                "Using {}/{} (use /model to switch)",
                route.provider, route.model
            );
            return Ok(Selection {
                provider: (client, model_ref(&route)),
                route: Some(route),
                effort: None,
                notice: Some(notice),
            });
        }
    }
    Ok(Selection {
        provider: unavailable_route(None),
        route: None,
        effort: None,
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
    let mut route = ion_coding::config::Provider::find("openai")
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
