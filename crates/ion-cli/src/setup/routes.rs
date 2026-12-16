use super::input;
use crate::{Result, args::RouteArgs};
use ion_coding::config::{Config, ConfigError, IonHome, PROVIDERS, Provider, Route};
use ion_wire::{Effort, ModelId, ModelRef, ProviderId};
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

pub fn set_route(home: &IonHome, args: RouteArgs, context_window: Option<u64>) -> Result<Route> {
    home.update_config(|cfg| {
        let mut route = match cfg.route(&args.provider, &args.model).cloned() {
            Some(route) => route,
            None => match Provider::find(&args.provider) {
                Some(p) => p.route(args.model),
                None => Route {
                    provider: args.provider,
                    model: args.model,
                    wire: args
                        .wire
                        .ok_or_else(|| input("custom routes require --wire"))?
                        .into(),
                    endpoint: args
                        .endpoint
                        .clone()
                        .ok_or_else(|| input("custom routes require --endpoint"))?,
                    api_key_env: None,
                    chat_token_field: None,
                    context_window: None,
                    reported_context_window: None,
                    pricing: None,
                    default_effort: None,
                },
            },
        };
        if let Some(wire) = args.wire {
            let wire = wire.into();
            if route.wire != wire {
                route.chat_token_field = None;
                route.reported_context_window = None;
            }
            route.wire = wire;
        }
        if let Some(url) = args.endpoint
            && route.endpoint != url
        {
            route.endpoint = url;
            route.reported_context_window = None;
            route.api_key_env = None;
        }
        if args.api_key_env.is_some() {
            route.api_key_env = args.api_key_env;
        }
        if args.chat_token_field.is_some() {
            route.chat_token_field = args.chat_token_field;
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
    let query = ion_tui::ModelQuery::resolve(spec, ids.iter().map(String::as_str));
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
