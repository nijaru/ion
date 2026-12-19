use super::input;
use crate::{Result, args::RouteArgs};
use ion_ai::{Effort, ModelId, ModelRef, ProviderId};
use ion_harness::config::{Config, ConfigError, IonHome, PROVIDERS, Provider, Route};
use std::io;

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

// A model ID alone cannot choose an API or a credential source at a shared URL.
pub(super) fn api(route: &Route) -> impl PartialEq + serde::Serialize + '_ {
    (route.wire, &route.api_key_env, &route.chat_token_field)
}

pub(super) fn connection(route: &Route) -> impl PartialEq + serde::Serialize + '_ {
    (&route.provider, &route.endpoint, api(route))
}

fn custom_model(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    let mut saved = cfg.routes().filter(|r| r.provider == provider);
    let Some(seed) = saved.next() else {
        return Err(input(
            "A new provider needs an API base URL. Add --endpoint http://localhost:8080/v1 or use /providers in the terminal."
        ).into());
    };
    // Never pick a server or credential source based on the active model.
    if saved.any(|r| connection(r) != connection(seed)) {
        return Err(input(format!(
            "{provider} has multiple connection settings. Specify --endpoint and any required --wire or --api-key-env options."
        )).into());
    }
    Ok(seed.for_model(model, None))
}

pub fn set_route(home: &IonHome, args: RouteArgs, context_window: Option<u64>) -> Result<Route> {
    home.update_config(|cfg| {
        let saved = cfg.route(&args.provider, &args.model);
        let mut route = if let Some(saved) = saved {
            saved.clone()
        } else if let Some(provider) = Provider::find(&args.provider) {
            provider.route(args.model)
        } else if let Some(url) = &args.endpoint {
            Route::new(args.provider, args.model, url)
        } else {
            custom_model(cfg, &args.provider, &args.model)?
        };
        if let Some(wire) = args.wire {
            let wire = wire.into();
            if route.wire != wire {
                route.chat_token_field = None;
            }
            route.wire = wire;
        }
        if let Some(url) = args.endpoint
            && route.endpoint != url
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
        if saved.is_some_and(|prev| connection(prev) != connection(&route)) {
            route.reported_context_window = None;
        }
        if context_window.is_some() {
            route.context_window = context_window;
        }
        cfg.select_route(route.clone());
        Ok(route)
    })
}

pub(super) fn qualified_route(cfg: &Config, provider: &str, model: &str) -> Result<Route> {
    if provider.is_empty() || model.is_empty() {
        return Err(input("model route must be PROVIDER/MODEL").into());
    }
    cfg.route(provider, model)
        .cloned()
        .or_else(|| Provider::find(provider).map(|p| p.route(model)))
        .ok_or_else(|| {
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

pub(super) fn select(cfg: &Config, model: Option<&str>) -> Result<(Route, Option<Effort>)> {
    let Some(spec) = model else {
        return Ok((cfg.active.clone().ok_or(ConfigError::NoRoute)?, None));
    };
    let routes: Vec<_> = cfg.catalog().collect();
    let ids: Vec<_> = routes
        .iter()
        .map(|r| format!("{}/{}", r.provider, r.model))
        .collect();
    let query = ion::ModelQuery::resolve(spec, ids.iter().map(String::as_str));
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
        qualified_route(cfg, provider, model)?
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
    Err(input(if ids.is_empty() && spec.contains('/') {
        format!("unknown route {spec}; configure it with ion use")
    } else if ids.is_empty() {
        format!("unknown model {spec}; run ion models or ion use")
    } else {
        format!("ambiguous model {spec}; choose {}", ids.join(", "))
    })
    .into())
}
