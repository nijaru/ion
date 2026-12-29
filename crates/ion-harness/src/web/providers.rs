//! Only these fixed endpoints can receive search credentials. Adapters plan one
//! request, never dispatch, retry, or choose a different product.
use super::{ToolError, evidence::Hit, failed, search::Request};
use crate::config::SearchProvider;
use native::Adapter;
use reqwest::{
    Client, RequestBuilder,
    header::{HeaderMap, HeaderValue},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;

mod deepseek;
mod exa;
mod firecrawl;
mod metadata;
pub(super) use metadata::{Metadata, Reply, retry_note};
pub(super) mod native;
mod parallel;

pub(super) type Account = [u8; 32];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Provider {
    Native(Adapter),
    ParallelFast,
    ExaLite,
    Firecrawl,
}
impl Provider {
    pub fn route(self) -> SearchProvider {
        match self {
            Self::Native(_) => SearchProvider::Native,
            Self::ParallelFast => SearchProvider::ParallelFast,
            Self::ExaLite => SearchProvider::ExaLite,
            Self::Firecrawl => SearchProvider::Firecrawl,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Self::Native(adapter) => adapter.id(),
            _ => self.route().id(),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Native(adapter) => adapter.label(),
            _ => self.route().label(),
        }
    }
}

pub(super) enum Plan {
    Model(Adapter),
    Post(&'static str, Value),
}
impl Plan {
    pub fn request(self, client: &Client, key: Option<&HeaderValue>) -> RequestBuilder {
        let Self::Post(url, body) = self else {
            unreachable!("model requests need a bound connection")
        };
        let request = client
            .post(url)
            .json(&body)
            .header(reqwest::header::ACCEPT, "application/json");
        match key {
            Some(value) => request.header("x-api-key", value.clone()),
            None => request,
        }
    }
}

pub(super) fn plan(p: Provider, r: &Request) -> Result<Plan, &'static str> {
    use Provider::*;
    match p {
        ParallelFast => parallel::plan(r),
        _ if r.query.len() > 1 => Err("requires one query"),
        ExaLite => Ok(exa::plan(r)),
        Firecrawl if r.date_range.any() => Err("cannot filter dates"),
        Firecrawl => firecrawl::plan(r),
        Native(adapter) => adapter.plan(r),
    }
}

fn domain_fields(body: &mut Value, r: &Request) {
    if !r.domains.include.is_empty() {
        body["includeDomains"] = serde_json::json!(r.domains.include)
    }
    if !r.domains.exclude.is_empty() {
        body["excludeDomains"] = serde_json::json!(r.domains.exclude)
    }
}
fn date(value: &str, end: bool) -> String {
    if value.contains('T') {
        value.into()
    } else if end {
        format!("{value}T23:59:59.999Z")
    } else {
        format!("{value}T00:00:00.000Z")
    }
}
fn pieces(value: &Value) -> Option<String> {
    let text = value
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then_some(text)
}
fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

pub(super) fn parse(p: Provider, root: &Value) -> Result<Vec<Hit>, ToolError> {
    use Provider::*;
    let (array, parse): (&Value, fn(&Value) -> Hit) = match p {
        Firecrawl if root["success"] == true => (&root["data"]["web"], firecrawl::hit),
        Native(Adapter::DeepSeek) => (&root["results"], deepseek::hit),
        ExaLite => (&root["results"], exa::hit),
        ParallelFast => (&root["results"], parallel::hit),
        _ => return Err(failed(format!("Invalid {} response", p.label()))),
    };
    let rows = array
        .as_array()
        .ok_or_else(|| failed(format!("Invalid {} response", p.label())))?;
    // Do not multiply a bounded JSON body into millions of empty Hit records.
    if rows.len() > 4096 {
        return Err(failed("Excessive result count"));
    }
    Ok(rows.iter().map(parse).collect())
}

fn refusal(p: Provider, status: u16) -> Option<&'static str> {
    use Provider::*;
    match (p, status) {
        (Firecrawl, 401 | 402 | 403 | 429) => {
            Some("keyless access refused (quota or sign-in required)")
        }
        (_, 401 | 403) => Some("authentication rejected"),
        (_, 429) => Some("quota exhausted (rate limit)"),
        (_, 402) => Some("insufficient credits"),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Limits {
    blocked: Mutex<HashMap<Account, Option<Instant>>>,
}
impl Limits {
    pub fn admit(&self, account: &Account) -> Result<(), Duration> {
        let blocked = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match blocked.get(account) {
            Some(None) => Err(Duration::MAX),
            Some(Some(until)) if *until > now => Err(*until - now),
            _ => Ok(()),
        }
    }
    fn observe(
        &self,
        p: Provider,
        account: &Account,
        status: u16,
        headers: &HeaderMap,
    ) -> Option<Duration> {
        let now = SystemTime::now();
        let retry = retry_after(headers, now);
        let delay = match p {
            Provider::Firecrawl if refusal(p, status).is_some() => Some(
                retry
                    .unwrap_or(Duration::from_secs(60))
                    .max(Duration::from_secs(1)),
            ),
            _ if matches!(status, 429 | 402) && refusal(p, status).is_some() => retry,
            _ => None,
        };
        if let Some(delay) = delay
            && !delay.is_zero()
        {
            let until = Instant::now().checked_add(delay);
            self.blocked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(*account)
                .and_modify(|old| *old = old.zip(until).map(|(a, b)| a.max(b)))
                .or_insert(until);
        }
        delay.or(retry)
    }
}
fn number(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    if raw.len() > 4096
        || !raw.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || raw.ends_with('.')
        || raw.starts_with('.')
    {
        return None;
    }
    raw.parse::<f64>().ok().filter(|n| n.is_finite())
}
fn quota_field(headers: &HeaderMap, field: &str) -> Vec<Option<f64>> {
    headers
        .get(format!("x-ratelimit-{field}"))
        .or_else(|| headers.get(format!("x-rate-limit-{field}")))
        .and_then(|s| s.to_str().ok())
        .filter(|s| s.len() <= 4096)
        .unwrap_or("")
        .split(',')
        .take(8)
        .map(number)
        .collect()
}

fn quota_note(headers: &HeaderMap) -> Option<String> {
    let limits = quota_field(headers, "limit");
    let remaining = quota_field(headers, "remaining");
    let display = |n: Option<f64>| n.map_or_else(|| "?".into(), |n| n.to_string());
    let mut windows = Vec::new();
    for i in 0..4 {
        let limit = limits.get(i).copied().flatten();
        let left = remaining.get(i).copied().flatten();
        if limit.is_some() || left.is_some() {
            windows.push(format!("{}/{} window-{i}", display(left), display(limit)))
        }
    }
    (!windows.is_empty()).then(|| format!("Usage: rate limits {}", windows.join(", ")))
}

fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|h| number(h.to_str().ok()?))
    {
        return Some(Duration::from_millis(ms.round() as u64));
    }
    let raw = headers.get("retry-after")?.to_str().ok()?;
    if raw.len() > 4096 {
        return None;
    }
    let raw = raw.trim();
    if let Some(seconds) = number(raw) {
        let ms = seconds * 1000.;
        return ms
            .is_finite()
            .then(|| Duration::from_millis(ms.round() as u64));
    }
    let date = httpdate::parse_http_date(raw).ok()?;
    (httpdate::fmt_http_date(date) == raw).then(|| date.duration_since(now).unwrap_or_default())
}
