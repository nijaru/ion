use std::{
    collections::{BTreeMap, BTreeSet, HashSet, btree_map::Entry},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use ion_ai::http::{Endpoint, WireFormat};
use ion_harness::config::{Config, Connection, IonHome, PROVIDERS, Route};
use reqwest::{
    Client, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;

pub(super) mod acp;
pub(crate) use acp::acp_catalogs;
mod disk;

const BODY_LIMIT: usize = 256 * 1024;

type Key = (String, Url);
type Snapshots = BTreeMap<Key, Arc<Snapshot>>;

struct Snapshot {
    seed: Route,
    rows: Vec<Route>,
}

impl Snapshot {
    fn backed_by(&self, cfg: &Config) -> bool {
        cfg.providers
            .iter()
            .any(|p| p.key() == self.seed.connection())
    }
}

// Only the in-flight refresh needs the configuration it started with.
struct Refresh {
    generation: u64,
    providers: Vec<Connection>,
}

#[derive(Clone, Default)]
pub(super) struct Cache {
    writes: Arc<tokio::sync::Mutex<()>>,
    restored: bool,
    generation: u64,
    snapshots: Snapshots,
    peers: BTreeMap<String, Arc<ion_harness::routes::AcpCatalog>>,
}

pub(super) fn cached_literals(
    home: &IonHome,
    cfg: &Config,
    provider: Option<&str>,
    model: &str,
) -> Vec<String> {
    cfg.providers
        .iter()
        .filter(|p| provider.is_none_or(|id| p.id.eq_ignore_ascii_case(id)) && discoverable(p.wire))
        .filter_map(|p| disk::load(home, p.key()))
        .flatten()
        .filter(|r| {
            r.model.eq_ignore_ascii_case(model) && cfg.route(&r.provider, &r.model).is_none()
        })
        .map(|r| format!("{}/{}", r.provider, r.model))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

impl Cache {
    pub(super) fn peer(
        &self,
        peer: &ion_harness::config::AcpProvider,
    ) -> Option<Arc<ion_harness::routes::AcpCatalog>> {
        self.peers
            .get(&peer.id)
            .filter(|c| c.provider == *peer)
            .cloned()
    }

    pub(super) fn restore(&mut self, home: &IonHome, cfg: &Config) {
        for peer in cfg.acp_providers() {
            if self.peers.get(&peer.id).is_none_or(|c| c.provider != peer)
                && let Some(catalog) = acp::cached(home, &peer)
            {
                self.peers.insert(peer.id, Arc::new(catalog));
            }
        }
        if self.restored {
            return;
        }
        self.restored = true;
        for (key, (seed, _)) in endpoints(home, &cfg.providers) {
            if let Some(rows) = disk::load(home, seed.connection()) {
                self.snapshots
                    .entry(key)
                    .or_insert_with(|| Arc::new(Snapshot { seed, rows }));
            }
        }
    }

    // A cancelled catalog worker never publishes. If a probe completed while
    // the first snapshot was loading, its live rows take precedence over disk.
    pub(super) fn accept_restore(&mut self, snapshot: Self) {
        if self.generation == snapshot.generation {
            self.peers = snapshot.peers;
        }
        if !self.restored && self.generation == snapshot.generation {
            for (key, saved) in snapshot.snapshots {
                self.snapshots.entry(key).or_insert(saved);
            }
            self.restored = true;
        }
    }

    fn begin(&mut self, cfg: &Config) -> Refresh {
        self.snapshots.retain(|_, snapshot| snapshot.backed_by(cfg));
        self.generation += 1;
        Refresh {
            generation: self.generation,
            providers: cfg.providers.clone(),
        }
    }

    fn replace(&mut self, refresh: Refresh, cfg: &Config, found: Snapshots) -> Snapshots {
        if refresh.generation != self.generation || cfg.providers != refresh.providers {
            return Snapshots::new();
        }
        self.snapshots.extend(found.clone());
        found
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
            .providers
            .iter()
            .flat_map(|p| {
                p.models
                    .iter()
                    .map(move |m| ((p.id.as_str(), m.id.as_str()), p.key()))
            })
            .collect();
        let mut unique = BTreeMap::new();
        for ((provider, url), snapshot) in &self.snapshots {
            if !snapshot.backed_by(cfg) {
                continue;
            }
            // Even a cached catalog becomes ambiguous when a second account
            // or API is configured at the same URL.
            let mixed = cfg.providers.iter().any(|p| {
                &p.id == provider
                    && discoverable(p.wire)
                    && !p.key().same_api(snapshot.seed.connection())
                    && catalog_url(&p.endpoint).as_ref() == Some(url)
            });
            for row in &snapshot.rows {
                let key = (row.provider.as_str(), row.model.as_str());
                if configured.get(&key).is_some_and(|saved| {
                    !saved.same_api(row.connection())
                        || catalog_url(saved.endpoint).as_ref() != Some(url)
                }) {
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

fn persist(home: &IonHome, found: Snapshots) {
    for snapshot in found.values() {
        // A read-only home must not disable discovery.
        let _ = disk::save(home, snapshot);
    }
}

pub(super) enum Scope<'a> {
    Picker(Option<&'a str>),
    ColdPeers(Option<&'a str>),
}

pub(super) async fn refresh(
    home: &IonHome,
    cache: &Mutex<Cache>,
    scope: Scope<'_>,
    env: Option<ion_harness::ChildEnv>,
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
    let (provider, cold) = match scope {
        Scope::Picker(id) => (id, false),
        Scope::ColdPeers(id) => (id, true),
    };
    let mut commands = if env.is_some() {
        cfg.acp_providers()
    } else {
        Vec::new()
    };
    let refresh = {
        let mut cache = lock()?;
        commands.retain(|p| {
            provider.is_none_or(|id| p.id.eq_ignore_ascii_case(id))
                && (!cold || cache.peer(p).is_none())
        });
        if cold && commands.is_empty() {
            return Ok(());
        }
        cache.begin(&cfg)
    };
    let mut env = env.unwrap_or_default();
    env.deny(super::credential_names(&cfg, None));
    let peers = acp::scan(commands, env);
    let provider = provider.map(str::to_owned);
    let source = home.clone();
    let client = Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .build()
        .map_err(|_| "Could not initialize model discovery".to_owned())?;
    let (refresh, endpoints) = tokio::task::spawn_blocking(move || {
        let providers = refresh.providers.iter().filter(|r| {
            !cold
                && provider
                    .as_ref()
                    .is_none_or(|p| r.id.eq_ignore_ascii_case(p))
        });
        let endpoints = endpoints(&source, providers);
        (refresh, endpoints)
    })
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
    let (listings, ()) = tokio::join!(peers, async {
        while let Some((key, seed, rows)) = probes.next().await {
            if let Some(rows) = rows {
                found.insert(key, Arc::new(Snapshot { seed, rows }));
            } else {
                failed.push(seed.provider);
            }
        }
    });
    // A dropped picker can leave a blocking save running. Serialize publication
    // through the last rename, without blocking readers or new probes.
    let writes = lock()?.writes.clone();
    let permit = writes.lock_owned().await;
    let cfg = load().await?;
    let current = cfg.acp_providers();
    let mut saved = Vec::new();
    let accepted = {
        let mut cache = lock()?;
        if cache.generation == refresh.generation {
            for (peer, listing) in listings {
                if !current.contains(&peer) {
                    continue;
                }
                if let Some(listing) = listing
                    && let Some(catalog) = listing.catalog(&peer)
                {
                    cache.peers.insert(peer.id.clone(), Arc::new(catalog));
                    saved.push((peer, listing));
                } else {
                    failed.push(peer.id);
                }
            }
        }
        cache.replace(refresh, &cfg, found)
    };
    if !accepted.is_empty() || !saved.is_empty() {
        let home = home.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            persist(&home, accepted);
            for (peer, listing) in saved {
                let _ = disk::write(&home, &peer, &listing);
            }
        })
        .await
        .map_err(|err| err.to_string())?;
    }
    if failed.is_empty() {
        return Ok(());
    }
    failed.dedup();
    Err(format!(
        "Could not refresh {}; showing saved and cached models",
        failed.join(", ")
    ))
}

fn endpoints<'a>(
    home: &IonHome,
    providers: impl IntoIterator<Item = &'a Connection>,
) -> BTreeMap<Key, (Route, Endpoint)> {
    let cloud: HashSet<_> = PROVIDERS
        .iter()
        .filter_map(|p| Url::parse(p.endpoint).ok())
        .filter_map(|url| url.host_str().map(str::to_owned))
        .collect();
    let resolve = home.catalog_resolver();
    let mut endpoints = BTreeMap::new();
    for provider in providers {
        if !discoverable(provider.wire) || PROVIDERS.iter().any(|p| p.id == provider.id) {
            continue;
        }
        let Some((route, ep)) = provider.models.iter().find_map(|m| {
            let route = provider.key().route(&m.id);
            resolve(&route).map(|ep| (route, ep))
        }) else {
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

fn catalog_url(endpoint: &str) -> Option<Url> {
    Url::parse(endpoint).ok().and_then(models_url)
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
        models
            .entry(id)
            .and_modify(|previous| *previous = previous.or(window))
            .or_insert(window);
    }
    // Only an explicitly empty catalog may clear the previous snapshot.
    if models.is_empty() && lists.into_iter().flatten().any(|rows| !rows.is_empty()) {
        return None;
    }
    Some(
        models
            .into_iter()
            .map(|(id, window)| route.for_model(id, window))
            .collect(),
    )
}

#[tokio::test]
async fn large_catalog_survives_oversized_chunked_refresh_and_offline_restart() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed = Route::new(
        "lab",
        "base",
        format!("http://{}/v1", listener.local_addr().unwrap()),
    );
    home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
        cfg.select_route(seed.clone());
        Ok(())
    })
    .unwrap();
    let mut rows: Vec<_> = (1..1000)
        .rev()
        .map(|i| serde_json::json!({"id": format!("model-{i:03}")}))
        .collect();
    rows.push(serde_json::json!({"id":"base:high"}));
    rows.push(serde_json::json!({"id":"model-999","meta":{"n_ctx":8192}}));
    let body = serde_json::json!({"data":rows}).to_string();
    assert!(body.len() < BODY_LIMIT);
    let server = tokio::spawn(async move {
        for data in [body, format!("{{\"data\":[]}}{}", " ".repeat(BODY_LIMIT))] {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(conn.read_u8().await.unwrap());
            }
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            for chunk in data.as_bytes().chunks(16384) {
                conn.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                conn.write_all(chunk).await.unwrap();
                conn.write_all(b"\r\n").await.unwrap();
            }
            let _ = conn.write_all(b"0\r\n\r\n").await;
        }
    });
    let cfg = home.load().unwrap();
    let cache = Mutex::new(Cache::default());
    refresh(&home, &cache, Scope::Picker(None), None)
        .await
        .unwrap();
    assert_eq!(cache.lock().unwrap().routes(&cfg).count(), 1000);
    assert!(
        refresh(&home, &cache, Scope::Picker(None), None)
            .await
            .is_err()
    );
    assert_eq!(cache.lock().unwrap().routes(&cfg).count(), 1000);
    server.await.unwrap();
    let mut restarted = Cache::default();
    restarted.restore(&home, &cfg);
    let routes: Vec<_> = restarted.routes(&cfg).collect();
    assert_eq!(routes.len(), 1000);
    assert_eq!(routes[999], &seed.for_model("model-999", Some(8192)));
    assert_eq!(
        super::routes::select(&home, &cfg, Some("lab/base:high")).unwrap(),
        (seed.for_model("base:high", None), None)
    );
}

#[cfg(test)]
#[test]
fn cached_literal_never_picks_an_account_or_survives_a_connection_change() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let seed = Route::new("lab", "base", "http://localhost:8000/v1");
    let mut cfg = Config::default();
    cfg.select_route(seed.clone());
    let spec = "lab/base:high";
    disk::save(
        &home,
        &Snapshot {
            seed: seed.clone(),
            rows: vec![seed.for_model("base:high", None)],
        },
    )
    .unwrap();
    let select = |cfg: &Config| super::routes::select(&home, cfg, Some(spec));
    assert_eq!(
        select(&cfg).unwrap(),
        (seed.for_model("base:high", None), None)
    );
    let mut other = seed.for_model("second", None);
    other.api_key_env = Some("OTHER_ACCOUNT".into());
    cfg.update_route(other);
    assert!(
        select(&cfg)
            .unwrap_err()
            .to_string()
            .contains("multiple connection settings")
    );
    cfg.providers.remove(0);
    let (route, effort) = select(&cfg).unwrap();
    assert_eq!(route.model, "base");
    assert_eq!(route.api_key_env.as_deref(), Some("OTHER_ACCOUNT"));
    assert_eq!(effort, Some(ion_ai::Effort::High));
}

#[test]
fn refresh_replaces_only_its_endpoint_and_rejects_retired_sources() {
    let route =
        |model: &str, port| Route::new("local", model, format!("http://localhost:{port}/v1"));
    let a = route("seed-a", 8000);
    let b = route("seed-b", 8001);
    let found = |seed: &Route, rows| {
        let url = models_url(Url::parse(&seed.endpoint).unwrap()).unwrap();
        (
            (seed.provider.clone(), url),
            Arc::new(Snapshot {
                seed: seed.clone(),
                rows,
            }),
        )
    };
    let mut cfg = Config::default();
    cfg.update_route(a.clone());
    cfg.update_route(b.clone());
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let mut cache = Cache::default();
    let g = cache.begin(&cfg);
    persist(
        &home,
        cache.replace(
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
        ),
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
    // A catalog cannot identify which account or token field a new model needs.
    for other in [
        Route {
            api_key_env: Some("SECOND_KEY".into()),
            ..route("second", 8000)
        },
        Route {
            chat_token_field: Some("max_tokens".into()),
            ..route("second", 8000)
        },
    ] {
        cfg.update_route(other);
        assert_eq!(cache.candidates(&cfg).get(&("local", "old")), Some(&None));
        assert!(visible(&cfg).contains(&("other".into(), b.endpoint.clone())));
        cfg.providers.pop();
    }
    let mut responses = route("responses", 8000);
    responses.wire = WireFormat::Responses;
    responses.endpoint.push('/');
    cfg.update_route(responses);
    assert_eq!(cache.candidates(&cfg).get(&("local", "old")), Some(&None));
    cfg.providers.pop();
    cfg.update_route(route("shared", 8000));
    assert!(visible(&cfg).contains(&("shared".into(), a.endpoint.clone())));
    cfg.providers[0].models.pop();
    // A slower earlier probe must not overwrite the newer listing
    // in memory or on disk, even with identical configuration.
    let stale = cache.begin(&cfg);
    let mut retired = cache.clone();
    retired.restore(&home, &cfg);
    let current = cache.begin(&cfg);
    let mut loading = cache.clone();
    loading.restore(&home, &cfg);
    persist(
        &home,
        cache.replace(current, &cfg, [found(&a, vec![])].into()),
    );
    persist(
        &home,
        cache.replace(stale, &cfg, [found(&a, vec![route("late", 8000)])].into()),
    );
    cache.accept_restore(retired);
    assert!(!cache.restored);
    cache.accept_restore(loading);
    assert!(cache.restored);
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
    let g = cache.begin(&cfg);
    cfg.update_route(route("seed-b", 8002));
    persist(
        &home,
        cache.replace(g, &cfg, [found(&b, vec![route("late", 8001)])].into()),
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
