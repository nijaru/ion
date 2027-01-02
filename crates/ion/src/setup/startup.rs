use ion_ai::{ModelRef, WireError};
use ion_harness::routes::{ModelBinding, model_ref, qualified_route};
use ion_harness::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, IonHome, PROVIDERS, default_model},
};
use ion_session::sqlite::{ReopenCut, ReopenIdentity};

use super::{
    prepare::{Selection, Source},
    reopen::route_id,
    routes::select,
};
use crate::Result;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Headless,
    Terminal,
    SettleOperator,
}

pub(super) fn launch(
    home: &IonHome,
    cfg: &Config,
    agent: Option<&str>,
    model: Option<&str>,
    saved: Option<&ReopenIdentity>,
    mode: Mode,
    opts: &super::Options,
) -> Result<Selection> {
    if mode == Mode::SettleOperator {
        // An unknown command outcome blocks every dependent prompt. Settle
        // without activating a backend or changing the saved agent binding.
        return Ok(Selection::native(
            ModelBinding::unavailable(saved.and_then(|s| s.model.clone())),
            None,
            None,
            None,
        ));
    }
    let default = cfg.default_model.as_deref().or(cfg.last_model.as_deref());
    let Some(agent) = agent else {
        let selected = resolve(home, cfg, model, saved, default, mode)?;
        // A saved default must not lock a restricted launch out of /model.
        // Hold any startup prompt rather than choosing a different owner for it.
        if mode == Mode::Terminal
            && saved.is_none()
            && model.is_none()
            && let Source::Agent(peer) = &selected.source
            && let Some(reason) = opts.peer_restriction(peer)
        {
            return Ok(Selection::native(
                ModelBinding::unavailable(None),
                None,
                None,
                Some(format!("{reason} · choose a native model with /model")),
            ));
        }
        return Ok(selected);
    };
    // --agent constrains the owner, not the model. Keep saved IDs literal,
    // including those that happen to end in an effort suffix.
    let owner = super::peer::Agent::lookup(cfg, agent)?;
    if let Some(spec) = model {
        return resolve(home, cfg, Some(&owner.qualify(spec)?), saved, default, mode);
    }
    if let Some(session) = saved
        && (session.cut == ReopenCut::Model || owner.accepts(session)?)
    {
        return resolve(home, cfg, None, saved, default, mode);
    }
    // A configured fallback is also an exact ID, not an explicit query.
    let fallback = owner.default_model(cfg);
    resolve(home, cfg, None, None, fallback.as_deref(), mode)
}

fn resolve(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
    saved: Option<&ReopenIdentity>,
    default: Option<&str>,
    mode: Mode,
) -> Result<Selection> {
    // Only an interrupted model turn takes precedence over an explicit choice.
    let required = saved.is_some_and(|s| s.cut == ReopenCut::Model);
    let binding = saved
        .filter(|_| required || model.is_none())
        .and_then(|s| s.model.as_ref());
    let saved_id = binding.map(route_id);
    let spec = saved_id.as_deref().or(model).or(default);
    if let Some(spec) = spec
        && let Some(peer) =
            super::peer::select(home, cfg, spec, binding.is_some() || model.is_none())?
    {
        return Ok(peer);
    }
    let route = match (binding, model) {
        (Some(saved), _) => qualified_route(cfg, &saved.provider.0, &saved.model.0)
            .map(|r| (r, None))
            .map_err(Into::into),
        (None, Some(spec)) => select(home, cfg, spec),
        (None, None) => default
            .and_then(|id| id.split_once('/'))
            .and_then(|(p, m)| cfg.route(p, m))
            .map(|route| (route, None))
            .ok_or_else(|| ConfigError::NoRoute.into()),
    };
    // Keep the selected route's policy even if building its client fails.
    let (route, effort, err) = match route {
        Ok((route, effort)) => match ModelBinding::current(home, &route) {
            Ok(provider) => {
                return Ok(Selection::native(provider, Some(route), effort, None));
            }
            Err(err) => (Some(route), effort, err.into()),
        },
        Err(err) => (None, None, err),
    };
    let unavailable = binding.cloned().or_else(|| route.as_ref().map(model_ref));
    if mode != Mode::Terminal {
        return Err(err);
    }
    let status = AuthStore::new(home.clone()).status();
    if matches!(status, AuthStatus::UnsafeStorage(_)) {
        return Err(WireError::Auth(status.label()).into());
    }
    let missing_auth = match err.downcast_ref::<ConfigError>() {
        Some(ConfigError::Credential(_)) => true,
        Some(ConfigError::Wire(WireError::Auth(_))) => {
            route
                .as_ref()
                .is_some_and(|r| r.provider == CODEX_PROVIDER_ID)
                && !status.is_usable()
        }
        _ => false,
    };
    if model.is_some() && binding.is_none() && !missing_auth {
        return Err(err);
    }
    if let Some(saved) = unavailable {
        let notice = match binding {
            Some(_) if required => paused_notice(&saved),
            Some(_) => format!(
                "Saved model {} unavailable; run /login or /model (Ctrl+L): {err}",
                route_id(&saved)
            ),
            None => format!(
                "Active model {} unavailable; run /login or /model (Ctrl+L): {err}",
                route_id(&saved)
            ),
        };
        return Ok(Selection::native(
            ModelBinding::unavailable(Some(saved)),
            route,
            effort,
            Some(notice),
        ));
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
    for route in cfg.routes().chain(defaults) {
        if let Ok(provider) = ModelBinding::current(home, &route) {
            let notice = format!(
                "Using {}/{} (use /model to switch)",
                route.provider, route.model
            );
            return Ok(Selection::native(provider, Some(route), None, Some(notice)));
        }
    }
    Ok(Selection::native(
        ModelBinding::unavailable(None),
        None,
        None,
        None,
    ))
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
    let mut route = ion_harness::config::Provider::find("openai")
        .ok_or("missing built-in")?
        .route("fixture");
    route.api_key_env = Some("ION_TEST_MISSING_ROUTE_KEY".into());
    route.context_window = Some(123_456);
    let mut cfg = Config::default();
    cfg.select_route(route.clone());
    let launch = |mode| resolve(&home, &cfg, None, None, cfg.default_model.as_deref(), mode);
    let selected = launch(Mode::Terminal)?;
    assert_eq!(selected.model, model_ref(&route));
    assert_eq!(
        selected.route().and_then(|r| r.context_window),
        route.context_window
    );
    assert!(selected.notice.is_some());
    assert!(launch(Mode::Headless).is_err());
    Ok(())
}
