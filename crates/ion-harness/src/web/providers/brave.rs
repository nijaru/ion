use super::super::search::Mode;
use super::{Hit, Plan, Request, quota_field, text};
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

pub(super) fn plan(r: &Request) -> Result<Plan, &'static str> {
    let mut terms = Vec::new();
    match r.domains.include.as_slice() {
        [] => (),
        [domain] => terms.push(format!("site:{domain}")),
        many => terms.push(format!("(site:{})", many.join(" OR site:"))),
    }
    terms.push(r.query[0].clone());
    terms.extend(r.domains.exclude.iter().map(|d| format!("-site:{d}")));
    let mut url = Url::parse("https://api.search.brave.com/res/v1/web/search")
        .map_err(|_| "invalid endpoint")?;
    url.query_pairs_mut()
        .append_pair("q", &terms.join(" "))
        .append_pair("count", &r.max_results.to_string());
    if r.mode == Mode::Fresh {
        url.query_pairs_mut().append_pair("freshness", "pm");
    }
    Ok(Plan::Get(url))
}
pub(super) fn hit(row: &Value) -> Hit {
    let mut hit = Hit::new(
        row,
        text(&row["description"]).or_else(|| text(&row["snippet"])),
        text(&row["published"]).or_else(|| text(&row["page_age"])),
    );
    if ["title", "description", "published"]
        .iter()
        .any(|k| !row[k].is_null() && !row[k].is_string())
    {
        hit.url.clear()
    }
    hit
}

pub(super) fn delay(
    headers: &HeaderMap,
    now: SystemTime,
    mut delay: Option<Duration>,
) -> Option<Duration> {
    let limits = quota_field(headers, "limit");
    let resets = quota_field(headers, "reset");
    for (i, left) in quota_field(headers, "remaining").into_iter().enumerate() {
        if left != Some(0.) || limits.get(i) == Some(&Some(0.)) {
            continue;
        }
        let wait = match resets.get(i).copied().flatten() {
            None => Duration::MAX, // An exhausted window with no reported reset stays closed.
            Some(n) if n >= 1e9 => {
                let epoch = Duration::from_millis(if n >= 1e12 {
                    n as u64
                } else {
                    (n * 1000.) as u64
                });
                epoch.saturating_sub(now.duration_since(UNIX_EPOCH).unwrap_or_default())
            }
            Some(n) => Duration::from_millis((n * 1000.).round() as u64),
        };
        delay = delay.max(Some(wait));
    }
    delay
}
