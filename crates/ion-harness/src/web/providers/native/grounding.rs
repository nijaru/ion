use super::Hit;
use crate::web::{public_url, search::SendError};
use reqwest::{Client, Method, Request, Response, header::LOCATION};
use std::{collections::HashMap, time::Duration};
use tokio::time::{Instant, timeout_at};

/// Gemini typically supplies an opaque Google attribution link. Inspect one
/// Location header at the fixed Google origin, never request its destination.
/// Keep the original grounding URL if resolution fails or runs out of time.
pub(in crate::web) async fn resolve(
    hits: &mut [Hit],
    limit: usize,
    deadline: Instant,
    client: &Client,
    send: &mut impl AsyncFnMut(Client, Request) -> Result<Response, SendError>,
) {
    let now = Instant::now();
    let until = now + Duration::from_secs(5).min(deadline.saturating_duration_since(now) / 2);
    let mut resolved = HashMap::new();
    for hit in hits {
        let Ok(url) = public_url(&hit.url) else {
            continue;
        };
        if url.scheme() != "https"
            || url.domain() != Some("vertexaisearch.cloud.google.com")
            || !url.path().starts_with("/grounding-api-redirect/")
        {
            continue;
        }
        if let Some(target) = resolved.get(url.as_str()) {
            hit.url.clone_from(target);
            continue;
        }
        if resolved.len() >= limit || Instant::now() >= until {
            continue;
        }
        let request = Request::new(Method::HEAD, url.clone());
        if let Ok(Ok(response)) = timeout_at(until, send(client.clone(), request)).await
            && response.status().is_redirection()
            && let Some(location) = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
            && let Ok(target) = url.join(location)
            && let Ok(target) = public_url(target.as_str())
        {
            hit.url = target.into();
        }
        resolved.insert(url.to_string(), hit.url.clone());
    }
}
