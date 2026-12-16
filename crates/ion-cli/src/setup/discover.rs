use std::{
    collections::{BTreeMap, HashSet, btree_map::Entry},
    sync::Mutex,
    time::Duration,
};

use futures_util::{StreamExt, stream};
use ion_coding::config::{Config, IonHome, PROVIDERS, Route};
use ion_wire::http::{Endpoint, WireFormat};
use reqwest::{
    Client, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;

mod disk;

const BODY_LIMIT: usize = 256 * 1024;
const MODEL_LIMIT: usize = 200;

type Key = (String, Url);
type Snapshots = BTreeMap<Key, Snapshot>;

struct Snapshot {
    seed: Route,
    rows: Vec<Route>,
}

impl Snapshot {
    fn backed_by(&self, cfg: &Config) -> bool {
        let seed = &self.seed;
        cfg.route(&seed.provider, &seed.model).is_some_and(|r| {
            same_endpoint(r, seed)
                && r.api_key_env == seed.api_key_env
                && r.chat_token_field == seed.chat_token_field
        })
    }
}

#[derive(Default)]
pub(super) struct Cache {
    restored: bool,
    routes: Vec<Route>,
    generation: u64,
    snapshots: Snapshots,
}

impl Cache {
    pub(super) fn restore(&mut self, home: &IonHome, cfg: &Config) {
        if self.restored {
            return;
        }
        self.restored = true;
        for (key, (seed, ep)) in endpoints(home, cfg.routes().cloned().collect()) {
            if let Some(rows) = disk::load(home, &seed, &ep) {
                self.snapshots.entry(key).or_insert(Snapshot { seed, rows });
            }
        }
    }

    fn begin(&mut self, cfg: &Config) -> (u64, Vec<Route>) {
        self.snapshots.retain(|_, snapshot| snapshot.backed_by(cfg));
        self.routes = cfg.routes().cloned().collect();
        self.generation += 1;
        (self.generation, self.routes.clone())
    }

    fn replace(&mut self, home: &IonHome, generation: u64, cfg: &Config, found: Snapshots) {
        if generation == self.generation && cfg.routes().eq(&self.routes) {
            for snapshot in found.values() {
                // A read-only home must not disable discovery.
                let _ = disk::save(home, snapshot);
            }
            self.snapshots.extend(found);
        }
    }

    pub fn routes<'a>(&'a self, cfg: &'a Config) -> impl Iterator<Item = &'a Route> {
        self.candidates(cfg).into_values().flatten()
    }

    // Keep conflicts visible for disambiguation, but never expose either endpoint.
    pub fn candidates<'a>(
        &'a self,
        cfg: &Config,
    ) -> BTreeMap<(&'a str, &'a str), Option<&'a Route>> {
        let configured: BTreeMap<_, _> = cfg
            .routes()
            .map(|r| ((r.provider.as_str(), r.model.as_str()), r))
            .collect();
        let mut unique = BTreeMap::new();
        for ((provider, url), snapshot) in &self.snapshots {
            if !snapshot.backed_by(cfg) {
                continue;
            }
            // /models identifies models, not which inference API they accept.
            // Recheck even cached lists when a second wire is configured.
            let mixed = cfg.routes().any(|r| {
                &r.provider == provider
                    && discoverable(r.wire)
                    && r.wire != snapshot.seed.wire
                    && catalog_url(r).as_ref() == Some(url)
            });
            for row in &snapshot.rows {
                let key = (row.provider.as_str(), row.model.as_str());
                if configured.get(&key).is_some_and(|r| !same_endpoint(r, row)) {
                    continue;
                }
                // A provider/model ID must not pick an endpoint by map iteration order.
                unique
                    .entry(key)
                    .and_modify(|found| *found = None)
                    .or_insert_with(|| (!mixed || configured.contains_key(&key)).then_some(row));
            }
        }
        unique
    }
}

pub(super) async fn refresh(
    home: &IonHome,
    cache: &Mutex<Cache>,
    provider: Option<&str>,
) -> Result<(), String> {
    let load = || {
        let home = home.clone();
        async move {
            tokio::task::spawn_blocking(move || home.load())
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())
        }
    };
    let lock = || {
        cache
            .lock()
            .map_err(|_| "Model cache unavailable".to_owned())
    };
    let cfg = load().await?;
    let (generation, mut routes) = lock()?.begin(&cfg);
    if let Some(provider) = provider {
        routes.retain(|r| r.provider.eq_ignore_ascii_case(provider));
    }
    let source = home.clone();
    let client = Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .build()
        .map_err(|_| "Could not initialize model discovery".to_owned())?;
    let endpoints = tokio::task::spawn_blocking(move || endpoints(&source, routes))
        .await
        .map_err(|err| err.to_string())?;
    let mut probes = stream::iter(endpoints.into_iter().map(|(key, (seed, ep))| {
        let client = &client;
        async move {
            let rows = probe(client, ep, key.1.clone(), &seed).await;
            (key, seed, rows)
        }
    }))
    .buffered(4);
    let mut found = Snapshots::new();
    let mut failed = Vec::new();
    while let Some((key, seed, rows)) = probes.next().await {
        if let Some(rows) = rows {
            found.insert(key, Snapshot { seed, rows });
        } else {
            failed.push(seed.provider);
        }
    }
    let cfg = load().await?;
    lock()?.replace(home, generation, &cfg, found);
    if failed.is_empty() {
        return Ok(());
    }
    failed.dedup();
    Err(format!(
        "Could not refresh {}; showing saved and cached models",
        failed.join(", ")
    ))
}

fn endpoints(home: &IonHome, routes: Vec<Route>) -> BTreeMap<Key, (Route, Endpoint)> {
    let cloud: HashSet<_> = PROVIDERS
        .iter()
        .filter_map(|p| Url::parse(p.endpoint).ok())
        .filter_map(|url| url.host_str().map(str::to_owned))
        .collect();
    let mut endpoints = BTreeMap::new();
    for route in routes {
        if !discoverable(route.wire) || PROVIDERS.iter().any(|p| p.id == route.provider) {
            continue;
        }
        let Ok(ep) = home.resolve_endpoint(&route) else {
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
        match endpoints.entry((route.provider.clone(), url)) {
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
    endpoints
}

fn discoverable(wire: WireFormat) -> bool {
    matches!(wire, WireFormat::ChatCompletions | WireFormat::Responses)
}

fn catalog_url(route: &Route) -> Option<Url> {
    Url::parse(&route.endpoint).ok().and_then(models_url)
}

fn same_endpoint(saved: &Route, found: &Route) -> bool {
    saved.wire == found.wire
        && (saved.endpoint == found.endpoint
            || catalog_url(saved).is_some_and(|saved| Some(saved) == catalog_url(found)))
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
    let mut resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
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
    let lists = [body["data"].as_array(), body["models"].as_array()];
    if lists == [None, None] {
        return None;
    }
    let mut models = BTreeMap::<&str, Option<u64>>::new();
    for row in lists.into_iter().flatten().flatten() {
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
    // Only an explicitly empty catalog may clear the previous snapshot.
    if models.is_empty() && lists.into_iter().flatten().any(|rows| !rows.is_empty()) {
        return None;
    }
    Some(
        models
            .into_iter()
            .map(|(id, window)| discovered(route, id.into(), window))
            .collect(),
    )
}

fn discovered(seed: &Route, model: String, context_window: Option<u64>) -> Route {
    Route {
        model,
        context_window: None,
        reported_context_window: context_window,
        pricing: None,
        default_effort: None,
        ..seed.clone()
    }
}

#[cfg(test)]
#[test]
fn refresh_replaces_only_its_endpoint_and_rejects_retired_sources() {
    let route = |model: &str, port| Route {
        provider: "local".into(),
        model: model.into(),
        endpoint: format!("http://localhost:{port}/v1"),
        wire: WireFormat::ChatCompletions,
        api_key_env: None,
        chat_token_field: None,
        context_window: None,
        reported_context_window: None,
        pricing: None,
        default_effort: None,
    };
    let a = route("seed-a", 8000);
    let b = route("seed-b", 8001);
    let found = |seed: &Route, rows| {
        let url = models_url(Url::parse(&seed.endpoint).unwrap()).unwrap();
        (
            (seed.provider.clone(), url),
            Snapshot {
                seed: seed.clone(),
                rows,
            },
        )
    };
    let mut cfg = Config {
        routes: vec![a.clone(), b.clone()],
        ..Config::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let mut cache = Cache::default();
    let (g, _) = cache.begin(&cfg);
    cache.replace(
        &home,
        g,
        &cfg,
        [
            found(
                &a,
                vec![
                    route("old", 8000),
                    route("seed-b", 8000),
                    route("shared", 8000),
                ],
            ),
            found(
                &b,
                vec![
                    route("other", 8001),
                    route("seed-b", 8001),
                    route("shared", 8001),
                ],
            ),
        ]
        .into(),
    );
    let visible = |cfg: &Config| {
        cache
            .routes(cfg)
            .map(|r| (r.model.clone(), r.endpoint.clone()))
            .collect::<Vec<_>>()
    };
    assert!(!visible(&cfg).iter().any(|(model, _)| model == "shared"));
    assert_eq!(
        cache.candidates(&cfg).get(&("local", "shared")),
        Some(&None)
    );
    assert!(visible(&cfg).contains(&(b.model.clone(), b.endpoint.clone())));
    let mut responses = route("responses", 8000);
    responses.wire = WireFormat::Responses;
    responses.endpoint.push('/');
    cfg.routes.push(responses);
    assert_eq!(cache.candidates(&cfg).get(&("local", "old")), Some(&None));
    cfg.routes.pop();
    cfg.routes.push(route("shared", 8000));
    assert!(visible(&cfg).contains(&("shared".into(), a.endpoint.clone())));
    cfg.routes.pop();
    let (g, _) = cache.begin(&cfg);
    cache.replace(&home, g, &cfg, [found(&a, vec![])].into());
    assert_eq!(
        cache
            .routes(&cfg)
            .map(|r| r.model.as_str())
            .collect::<Vec<_>>(),
        ["other", "seed-b", "shared"]
    );
    let mut restarted = Cache::default();
    restarted.restore(&home, &cfg);
    assert_eq!(restarted.routes(&cfg).count(), 3);
    let (g, _) = cache.begin(&cfg);
    cfg.routes[1] = route("seed-b", 8002);
    cache.replace(
        &home,
        g,
        &cfg,
        [found(&b, vec![route("late", 8001)])].into(),
    );
    assert_eq!(cache.routes(&cfg).count(), 0);
    let mut restarted = Cache::default();
    restarted.restore(&home, &cfg);
    assert_eq!(restarted.routes(&cfg).count(), 0);
}

#[cfg(test)]
#[test]
fn catalog_url_uses_the_openai_compatible_base_path() {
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
