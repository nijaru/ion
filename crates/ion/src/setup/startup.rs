use ion_agent::{ExecutionBackend, ModelProvider};
use ion_ai::{Effort, ModelRef, WireError};
use ion_harness::routes::{ModelRoute, bind, model_ref, qualified_route, unavailable_route};
use ion_harness::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, IonHome, PROVIDERS, Route, default_model},
};
use ion_session::sqlite::{ReopenCut, ReopenIdentity};
use std::sync::Arc;

use super::{reopen::route_id, routes::select};
use crate::Result;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Headless,
    Terminal,
    SettleOperator,
}

pub(super) struct Selection {
    pub model: ModelRef,
    pub source: Source,
    pub effort: Option<Effort>,
    pub notice: Option<String>,
}

pub(super) enum Source {
    Native(Arc<dyn ModelProvider>, Option<Route>),
    Agent(ion_harness::config::AcpProvider, ion_ui::ModelMeta),
}

impl Selection {
    pub(super) fn native(
        (client, model): ModelRoute,
        route: Option<Route>,
        effort: Option<Effort>,
        notice: Option<String>,
    ) -> Self {
        Self {
            model,
            source: Source::Native(client, route),
            effort,
            notice,
        }
    }

    pub(super) fn route(&self) -> Option<&Route> {
        match &self.source {
            Source::Native(_, route) => route.as_ref(),
            Source::Agent(..) => None,
        }
    }

    pub(super) fn bind(
        &self,
        opts: &super::Options,
        env: &ion_harness::ChildEnv,
        explicit: Option<Effort>,
        inherited: Option<Effort>,
    ) -> Result<(ExecutionBackend, Option<Effort>)> {
        let effort =
            ion_harness::routes::resolve_effort(explicit, self.effort, self.route(), inherited)?;
        match &self.source {
            Source::Native(client, _) => Ok((ExecutionBackend::Model(client.clone()), effort)),
            Source::Agent(peer, meta) => {
                if let Some(level) = effort
                    && meta.efforts.is_some_and(|set| !set.contains(level))
                {
                    return Err(super::input(format!(
                        "Thinking level {} is unsupported by this model",
                        level.label()
                    ))
                    .into());
                }
                let default = meta
                    .default_effort
                    .filter(|&e| meta.efforts.is_none_or(|set| set.contains(e)));
                Ok((super::peer::backend(opts, peer, env)?, effort.or(default)))
            }
        }
    }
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
    let Some(agent) = agent else {
        let selected = resolve(home, cfg, model, saved, mode)?;
        // A saved default must not lock a restricted launch out of /model.
        // Hold any startup prompt rather than choosing a different owner for it.
        if mode == Mode::Terminal
            && saved.is_none()
            && model.is_none()
            && matches!(selected.source, Source::Agent(..))
            && let Some(reason) = opts.peer_restriction()
        {
            return Ok(Selection::native(
                unavailable_route(None),
                None,
                None,
                Some(format!("{reason} · choose a native model with /model")),
            ));
        }
        return Ok(selected);
    };
    let spec = super::peer::agent_model(cfg, agent, model)?;
    if agent == "ion" && spec.is_none() {
        // A pinned external route must not win over an explicit native owner.
        let mut native = cfg.clone();
        native.default_model = None;
        native.last_model = None;
        let first = native
            .routes()
            .next()
            .map(|r| format!("{}/{}", r.provider, r.model));
        return resolve(
            home,
            &native,
            first.as_deref(),
            saved.filter(|s| s.cut == ReopenCut::Model),
            mode,
        );
    }
    resolve(home, cfg, spec.as_deref(), saved, mode)
}

pub(super) fn resolve(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
    saved: Option<&ReopenIdentity>,
    mode: Mode,
) -> Result<Selection> {
    // Only an interrupted model turn takes precedence over an explicit choice.
    let required = saved.is_some_and(|s| s.cut == ReopenCut::Model);
    let binding = saved
        .filter(|_| required || model.is_none())
        .and_then(|s| s.model.as_ref());
    let saved_id = binding.map(route_id);
    let spec = saved_id
        .as_deref()
        .or(model)
        .or(cfg.default_model.as_deref())
        .or(cfg.last_model.as_deref());
    if let Some(spec) = spec
        && let Some(peer) =
            super::peer::select(home, cfg, spec, binding.is_some() || model.is_none())?
    {
        return Ok(peer);
    }
    let route = match binding {
        Some(saved) => qualified_route(cfg, &saved.provider.0, &saved.model.0)
            .map(|r| (r, None))
            .map_err(Into::into),
        None => select(home, cfg, model),
    };
    // Keep the selected route's policy even if building its client fails.
    let (route, effort, err) = match route {
        Ok((route, effort)) => match bind(home, &route) {
            Ok(provider) => {
                return Ok(Selection::native(provider, Some(route), effort, None));
            }
            Err(err) => (Some(route), effort, err.into()),
        },
        Err(err) => (None, None, err),
    };
    let unavailable = binding.cloned().or_else(|| route.as_ref().map(model_ref));
    if mode == Mode::SettleOperator && (unavailable.is_some() || model.is_none()) {
        return Ok(Selection::native(
            unavailable_route(unavailable),
            route,
            effort,
            None,
        ));
    }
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
            unavailable_route(Some(saved)),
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
        if let Ok(provider) = bind(home, &route) {
            let notice = format!(
                "Using {}/{} (use /model to switch)",
                route.provider, route.model
            );
            return Ok(Selection::native(provider, Some(route), None, Some(notice)));
        }
    }
    Ok(Selection::native(unavailable_route(None), None, None, None))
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
    let selected = resolve(&home, &cfg, None, None, Mode::Terminal)?;
    assert_eq!(selected.model, model_ref(&route));
    assert_eq!(
        selected.route().and_then(|r| r.context_window),
        route.context_window
    );
    assert!(selected.notice.is_some());
    assert!(resolve(&home, &cfg, None, None, Mode::Headless).is_err());
    Ok(())
}
