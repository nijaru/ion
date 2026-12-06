use std::{
    collections::{BTreeMap, HashSet, btree_map::Entry},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use ion_coding::config::{IonHome, PROVIDERS, Route};
use ion_wire::http::{Endpoint, WireFormat};
use reqwest::{
    Client, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;

const BODY_LIMIT: usize = 256 * 1024;
const MODEL_LIMIT: usize = 200;

pub(super) async fn models(home: &IonHome, routes: &[Route]) -> Vec<Route> {
    let Ok(client) = Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .build()
    else {
        return Vec::new();
    };
    let cloud: HashSet<_> = PROVIDERS
        .iter()
        .filter_map(|p| Url::parse(p.endpoint).ok())
        .filter_map(|url| url.host_str().map(str::to_owned))
        .collect();
    let mut endpoints = BTreeMap::new();
    for route in routes {
        if route.wire != WireFormat::ChatCompletions
            || PROVIDERS.iter().any(|p| p.id == route.provider)
        {
            continue;
        }
        let Ok(ep) = home.resolve_endpoint(route) else {
            continue;
        };
        if ep
            .base_url
            .host_str()
            .is_some_and(|host| cloud.contains(host.trim_end_matches('.')))
        {
            continue;
        }
        let Some(url) = models_url(ep.base_url.clone()) else {
            continue;
        };
        match endpoints.entry((route.provider.as_str(), url)) {
            Entry::Vacant(entry) => {
                entry.insert((route, ep));
            }
            Entry::Occupied(mut entry)
                if entry.get().1.api_key.is_none() && ep.api_key.is_some() =>
            {
                entry.insert((route, ep));
            }
            _ => {}
        }
    }
    stream::iter(endpoints.into_iter().map(|((_, url), (route, ep))| {
        let client = &client;
        async move { probe(client, ep, url, route).await.unwrap_or_default() }
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .flatten()
    .collect()
}

pub(super) fn same_endpoint(saved: &Route, found: &Route) -> bool {
    let url = |route: &Route| Url::parse(&route.endpoint).ok().and_then(models_url);
    saved.wire == found.wire
        && (saved.endpoint == found.endpoint
            || url(saved).is_some_and(|saved| Some(saved) == url(found)))
}

fn models_url(mut url: Url) -> Option<Url> {
    let root = url.path() == "/";
    let mut path = url.path_segments_mut().ok()?;
    path.pop_if_empty();
    if root {
        path.push("v1");
    }
    path.push("models");
    drop(path);
    Some(url)
}

async fn probe(client: &Client, ep: Endpoint, url: Url, route: &Route) -> Option<Vec<Route>> {
    let mut req = client.get(url).header(ACCEPT, "application/json");
    if let Some(key) = &ep.api_key {
        let mut value = HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
        value.set_sensitive(true);
        req = req.header(AUTHORIZATION, value);
    }
    let mut resp = req.send().await.ok()?.error_for_status().ok()?;
    if resp.content_length().is_some_and(|n| n > BODY_LIMIT as u64) {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(bytes) = resp.chunk().await.ok()? {
        if bytes.len() > BODY_LIMIT - buf.len() {
            return None;
        }
        buf.extend_from_slice(&bytes);
    }
    let body: Value = serde_json::from_slice(&buf).ok()?;
    let mut models = BTreeMap::<&str, Option<u64>>::new();
    for row in ["data", "models"]
        .iter()
        .filter_map(|key| body[*key].as_array())
        .flatten()
    {
        let Some(id) = row["id"]
            .as_str()
            .or_else(|| row["model"].as_str())
            .filter(|id| id.len() <= 1024 && ep.validate_model(id).is_ok())
        else {
            continue;
        };
        let window = row["meta"]["n_ctx"].as_u64().filter(|&n| n != 0);
        if let Some(previous) = models.get_mut(id) {
            *previous = previous.or(window);
        } else if models.len() < MODEL_LIMIT {
            models.insert(id, window);
        }
    }
    Some(
        models
            .into_iter()
            .map(|(id, window)| Route {
                model: id.into(),
                context_window: window,
                pricing: None,
                default_effort: None,
                ..route.clone()
            })
            .collect(),
    )
}

#[cfg(test)]
#[test]
fn catalog_url_uses_the_chat_base_path() {
    for (base, want) in [
        ("", "/v1/models"),
        ("/v1/", "/v1/models"),
        ("/v1", "/v1/models"),
        ("/proxy/openai/v1", "/proxy/openai/v1/models"),
    ] {
        let url = Url::parse(&format!("http://localhost{base}")).unwrap();
        assert_eq!(models_url(url).unwrap().path(), want);
    }
}
