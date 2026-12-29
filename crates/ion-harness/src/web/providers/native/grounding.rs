use super::Hit;
use crate::web::{public_url, search::SendError};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Method, Request, Response, Url, header::LOCATION};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

fn redirect(raw: &str) -> Option<Url> {
    let url = public_url(raw).ok()?;
    (url.scheme() == "https"
        && url.domain() == Some("vertexaisearch.cloud.google.com")
        && url.path().starts_with("/grounding-api-redirect/"))
    .then_some(url)
}

/// Inspect one Location header at the fixed Google origin, never request its
/// destination. Dropping the stream cancels all outstanding credentialless probes.
pub(in crate::web) async fn resolve(
    hits: &mut [Hit],
    limit: usize,
    deadline: Instant,
    client: &Client,
    send: &impl AsyncFn(Client, Request) -> Result<Response, SendError>,
) {
    let now = Instant::now();
    let until = now + Duration::from_secs(5).min(deadline.saturating_duration_since(now) / 2);
    let mut seen = HashSet::new();
    let urls: Vec<_> = hits
        .iter()
        .filter_map(|hit| redirect(&hit.url))
        .filter(|url| seen.insert(url.clone()))
        .take(limit)
        .collect();
    let mut probes = stream::iter(urls)
        .map(|url| async move {
            let request = Request::new(Method::HEAD, url.clone());
            let response = send(client.clone(), request).await.ok()?;
            if !response.status().is_redirection() {
                return None;
            }
            let location = response.headers().get(LOCATION)?.to_str().ok()?;
            let target = public_url(url.join(location).ok()?.as_str()).ok()?;
            Some((url, target))
        })
        .buffer_unordered(4);
    let mut resolved = HashMap::new();
    while Instant::now() < until
        && let Ok(Some(result)) = timeout_at(until, probes.next()).await
    {
        if let Some((url, target)) = result {
            resolved.insert(url, target);
        }
    }
    for hit in hits {
        if let Some(url) = redirect(&hit.url)
            && let Some(target) = resolved.get(&url)
        {
            hit.grounding_url = Some(url.into());
            hit.url = target.to_string();
        }
    }
}
