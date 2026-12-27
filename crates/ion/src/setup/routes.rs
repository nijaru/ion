use super::input;
use crate::{Result, args::RouteArgs};
use ion_ai::{
    Effort, HttpProvider, ModelId, ModelProvider, ModelRef, ProviderId, http::WireFormat,
};
use ion_harness::{
    auth::{AuthStore, CodexProvider, OAuthEndpoints, codex_endpoint_override},
    config::{Config, ConfigError, Credentials, IonHome, PROVIDERS, Route},
    routes::ModelRoute,
};
use std::{io, sync::Arc};

/// The client, identity and credential notice must describe the same accepted
/// connection. Resolution never searches for another route or provider.
pub(super) struct ModelBinding {
    pub client: ModelRoute,
    pub fast: bool,
    pub env: Option<String>,
}

pub(super) fn bind(home: &IonHome, route: &Route) -> Result<ModelRoute> {
    Ok(ModelBinding::resolve(home, route, None, Credentials::Current)?.client)
}

impl ModelBinding {
    pub fn resolve(
        home: &IonHome,
        route: &Route,
        fast: Option<bool>,
        credentials: Credentials,
    ) -> Result<Self> {
        let fast = fast.unwrap_or_else(|| route.default_fast());
        if fast && !route.supports_priority() {
            return Err(input("Fast mode is unavailable for this route").into());
        }
        let (mut ep, env) = home.bind_endpoint(route, credentials)?;
        let model = model_ref(route);
        let efforts = route.efforts();
        let provider: Arc<dyn ModelProvider> = if ep.wire == WireFormat::CodexResponses {
            if let Some(url) = codex_endpoint_override()? {
                ep.base_url = url;
            }
            Arc::new(
                CodexProvider::new(
                    AuthStore::new(home.clone()),
                    OAuthEndpoints::from_env()?,
                    ep,
                )?
                .with_efforts(model.model.0.clone(), efforts)
                .with_priority(fast),
            )
        } else {
            Arc::new(HttpProvider::new(ep)?.with_efforts(model.model.0.clone(), efforts))
        };
        Ok(Self {
            client: (provider, model),
            fast,
            env: env.map(str::to_owned),
        })
    }
}

pub(super) fn resolve_effort(
    explicit: Option<Effort>,
    suffix: Option<Effort>,
    route: Option<&Route>,
    fork_inherited: Option<Effort>,
) -> io::Result<Option<Effort>> {
    let effort = fork_inherited
        .or(explicit)
        .or(suffix)
        .or_else(|| route.and_then(Route::supported_default_effort));
    check_effort(route, effort)?;
    Ok(effort)
}

pub(super) fn check_effort(route: Option<&Route>, effort: Option<Effort>) -> io::Result<()> {
    if let Some((route, level)) = route.zip(effort)
        && !route.supports_effort(level)
    {
        return Err(input(format!(
            "Thinking level {} is unsupported by this model",
            level.label()
        )));
    }
    Ok(())
}

pub(super) fn model_ref(route: &Route) -> ModelRef {
    ModelRef {
        provider: ProviderId(route.provider.clone()),
        model: ModelId(route.model.clone()),
    }
}

pub(super) fn custom_model(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    let mut saved = cfg.providers.iter().filter(|p| p.id == provider);
    let Some(seed) = saved.next() else {
        return Err(input(format!(
            "unknown route {provider}/{model}; configure it with ion use {provider} {model} --endpoint URL"
        )).into());
    };
    // Never pick a server or credential source based on the active model.
    if saved.next().is_some() {
        return Err(input(format!(
            "{provider} has multiple connection settings. Bind the model with ion use {provider} {model} --endpoint URL and any required --wire or --api-key-env options."
        )).into());
    }
    Ok(seed.key().route(model))
}

// The HTTP client removes one trailing empty path segment before appending
// the resource. Do not normalize repeated slashes or any other URL changes.
fn base(url: &str) -> &str {
    url.strip_suffix('/')
        .filter(|s| !s.ends_with('/'))
        .unwrap_or(url)
}

pub fn set_route(home: &IonHome, args: RouteArgs, context_window: Option<u64>) -> Result<Route> {
    home.update_config(|cfg| {
        let saved = cfg.route(&args.provider, &args.model);
        let mut route = match &args.endpoint {
            Some(url) => cfg
                .bound_route(&args.provider, &args.model)
                .unwrap_or_else(|| Route::new(args.provider, args.model, url)),
            None => explicit_route(cfg, &args.provider, &args.model)?,
        };
        if let Some(wire) = args.wire {
            let wire = wire.into();
            if route.wire != wire {
                route.chat_token_field = None;
                route.chat_reasoning = None;
            }
            route.wire = wire;
        }
        if let Some(url) = args.endpoint
            && base(&route.endpoint) != base(&url)
        {
            route.endpoint = url;
            route.api_key_env = None;
        }
        if args.api_key_env.is_some() {
            route.api_key_env = args.api_key_env;
        }
        if args.chat_token_field.is_some() {
            route.chat_token_field = args.chat_token_field;
        }
        if saved.is_some_and(|prev| prev.connection() != route.connection()) {
            route.reported_context_window = None;
        }
        if context_window.is_some() {
            route.context_window = context_window;
        }
        cfg.select_route(route.clone());
        Ok(route)
    })
}

// Only explicit selections may introduce a model on a custom connection.
fn explicit_route(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    match cfg.bound_route(provider, model) {
        Some(route) => Ok(route),
        None => custom_model(cfg, provider, model),
    }
}

// The journal records an ID, not the connection. Recheck under the config
// lock before saving the binding, without changing the default.
pub(super) fn remember_binding(home: &IonHome, selected: &Route) -> Result<()> {
    home.update_config(|cfg| {
        let current = explicit_route(cfg, &selected.provider, &selected.model)?;
        if &current != selected {
            return Err(input("route changed during selection").into());
        }
        cfg.update_route(current);
        Ok(())
    })
}

pub(super) fn qualified_route(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    if provider.is_empty() || model.is_empty() {
        return Err(input("model route must be PROVIDER/MODEL").into());
    }
    cfg.bound_route(provider, model).ok_or_else(|| {
        input(format!(
            "unknown route {provider}/{model}; configure it with ion use"
        ))
        .into()
    })
}

pub(super) fn known_provider<'a>(provider: &str, ids: impl Iterator<Item = &'a str>) -> bool {
    ids.chain(PROVIDERS.iter().map(|p| p.id))
        .any(|id| id.eq_ignore_ascii_case(provider))
}

pub(super) fn select(
    home: &IonHome,
    cfg: &Config,
    model: Option<&str>,
) -> Result<(Route, Option<Effort>)> {
    let Some(spec) = model else {
        return Ok((cfg.active().ok_or(ConfigError::NoRoute)?, None));
    };
    let routes: Vec<_> = cfg.catalog().collect();
    let ids: Vec<_> = routes
        .iter()
        .map(|r| format!("{}/{}", r.provider, r.model))
        .collect();
    let query = ion_harness::routes::ModelQuery::resolve(spec, ids.iter().map(String::as_str));
    // A known literal ID wins over an effort suffix. A cached name may
    // disambiguate spelling, but must never pick a provider or connection.
    if query.effort.is_some() {
        let model = query
            .provider
            .and_then(|_| spec.split_once('/'))
            .map_or(spec, |(_, m)| m);
        let literals = super::discover::cached_literals(home, cfg, query.provider, model);
        if !literals.is_empty() {
            let literal =
                ion_harness::routes::ModelQuery::resolve(spec, literals.iter().map(String::as_str));
            if let (Some(_), [i]) = (query.provider, literal.matches.as_slice())
                && let Some((provider, model)) = literals[*i].split_once('/')
            {
                return Ok((explicit_route(cfg, provider, model)?, None));
            }
            return Err(input(format!(
                "Discovered literal model ID; specify {} or use --thinking for an effort override",
                literals.join(", ")
            ))
            .into());
        }
    }
    let name = query.name;
    let route = if !query.matches.is_empty() {
        unique_model(
            name,
            query.matches.iter().map(|&i| routes[i].clone()).collect(),
        )?
    } else if let Some((provider, model)) = name.split_once('/') {
        if provider.is_empty() || model.is_empty() {
            return Err(input("--model must be PROVIDER/MODEL or a model ID").into());
        }
        explicit_route(cfg, provider, model)?
    } else {
        let folded = name.to_ascii_lowercase();
        let partial = routes
            .into_iter()
            .filter(|r| !folded.is_empty() && r.model.to_ascii_lowercase().contains(&folded));
        unique_model(name, partial.collect())?
    };
    Ok((route, query.effort))
}

fn unique_model(spec: &str, mut matches: Vec<Route>) -> Result<Route> {
    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    let mut ids: Vec<_> = matches
        .iter()
        .map(|r| format!("{}/{}", r.provider, r.model))
        .collect();
    ids.sort();
    Err(input(if ids.is_empty() {
        format!("unknown model {spec}; run ion models or ion use")
    } else {
        format!("ambiguous model {spec}; choose {}", ids.join(", "))
    })
    .into())
}

#[test]
fn explicit_custom_model_requires_one_connection_even_at_a_shared_url() {
    let seed = Route::new("lab", "one", "http://127.0.0.1:8000/v1");
    let second = seed.for_model("two", None);
    for other in [
        Route {
            api_key_env: Some("LAB_KEY".into()),
            ..second.clone()
        },
        Route {
            wire: ion_ai::http::WireFormat::Responses,
            ..second.clone()
        },
        Route {
            chat_token_field: Some("max_tokens".into()),
            ..second
        },
    ] {
        let mut cfg = Config::default();
        cfg.select_route(seed.clone());
        cfg.update_route(other.clone());
        assert_eq!(explicit_route(&cfg, "lab", "two").unwrap(), other);
        assert!(explicit_route(&cfg, "lab", "three").is_err());
    }
}
