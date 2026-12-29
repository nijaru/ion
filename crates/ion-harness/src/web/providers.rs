//! Only these fixed endpoints can receive search credentials. Adapters plan one
//! request, never dispatch, retry, or choose a different product.
use super::{ToolError, evidence::Hit, failed, search::Request};
pub(super) use crate::config::SearchProvider as Provider;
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

mod brave;
mod deepseek;
mod exa;
mod firecrawl;
mod metadata;
pub(super) use metadata::{Metadata, Reply, retry_note};
pub(super) mod native;
mod parallel;

// Quotas follow the accepted credential source, not a model or pricing tier.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Account {
    Environment(String),
    Saved(Provider),
    Codex(String),
    Keyless,
}

impl Provider {
    pub(super) fn parallel(self) -> bool {
        matches!(
            self,
            Self::ParallelTurbo | Self::ParallelFast | Self::ParallelBasic | Self::ParallelAdvanced
        )
    }
    pub(super) fn exa(self) -> bool {
        matches!(self, Self::ExaLite | Self::ExaAuto)
    }
    pub(super) fn objective(self) -> bool {
        self.parallel() || self.exa()
    }
}

pub(super) enum Plan {
    Model(Adapter),
    Get(url::Url),
    Post(&'static str, Value),
}
impl Plan {
    pub fn request(
        self,
        client: &Client,
        key: Option<&(&'static str, HeaderValue)>,
    ) -> RequestBuilder {
        let request = match self {
            Self::Model(_) => unreachable!("model requests need a bound connection"),
            Self::Get(url) => client.get(url),
            Self::Post(url, body) => client.post(url).json(&body),
        }
        .header(reqwest::header::ACCEPT, "application/json");
        match key {
            Some((header, value)) => request.header(*header, value.clone()),
            None => request,
        }
    }
}

pub(super) fn plan(p: Provider, r: &Request) -> Result<Plan, &'static str> {
    use Provider::*;
    if r.query.len() > 1 && !p.parallel() {
        return Err("requires one query");
    }
    match p {
        ParallelTurbo => parallel::plan(r, "turbo"),
        ParallelFast => parallel::plan(r, "fast"),
        ParallelBasic => parallel::plan(r, "basic"),
        ParallelAdvanced => parallel::plan(r, "advanced"),
        ExaLite => Ok(exa::plan(r, "lite")),
        ExaAuto => Ok(exa::plan(r, "auto")),
        Firecrawl | Brave if r.date_range.any() => Err("cannot filter dates"),
        Firecrawl => firecrawl::plan(r),
        Brave => brave::plan(r),
        DeepSeek => Adapter::DeepSeek.plan(r),
        _ => Adapter::model(p).ok_or("no search adapter")?.plan(r),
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
        Brave => (&root["web"]["results"], brave::hit),
        DeepSeek => (&root["results"], deepseek::hit),
        _ if p.exa() => (&root["results"], exa::hit),
        _ if p.parallel() => (&root["results"], parallel::hit),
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
        // Brave does not document 402 as a pre-billing refusal.
        (Brave, 402) => None,
        (_, 402) => Some("insufficient credits"),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Limits {
    // Space Brave starts across the session; quota windows belong to an account.
    brave: tokio::sync::Mutex<Option<Instant>>,
    blocked: Mutex<HashMap<Account, Option<Instant>>>,
}
impl Limits {
    pub async fn admit(&self, p: Provider, account: &Account) -> Result<(), Duration> {
        self.available(account)?;
        if p == Provider::Brave {
            let mut next = self.brave.lock().await;
            if let Some(start) = *next
                && start > Instant::now()
            {
                tokio::time::sleep_until(start).await;
            }
            self.available(account)?;
            *next = Some(Instant::now() + Duration::from_secs(1));
        }
        Ok(())
    }
    fn available(&self, account: &Account) -> Result<(), Duration> {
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
            Provider::Brave => brave::delay(headers, now, retry),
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
                .entry(account.clone())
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
