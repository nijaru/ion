use super::{
    failed, public_url,
    search::{Mode, Request, instant},
};
use crate::config::SearchProvider as Provider;
use ion_agent::{ToolError, ToolOutput};
use ion_session::ToolEvidence;
use serde_json::Value;
use std::time::Duration;

pub(super) enum Excerpt {
    Retrieved,
    ProviderText,
    Summary,
}

pub(super) struct Hit {
    pub url: String,
    pub title: Option<String>,
    pub excerpt: Option<String>,
    pub kind: Excerpt,
    pub published: Option<String>,
}
impl Hit {
    pub fn new(row: &Value, excerpt: Option<String>, published: Option<String>) -> Self {
        Self {
            url: row["url"].as_str().unwrap_or_default().into(),
            title: row["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
            excerpt,
            kind: Excerpt::Retrieved,
            published,
        }
    }
    pub fn contains(&self, key: &str) -> bool {
        self.url.contains(key)
            || [&self.title, &self.excerpt, &self.published]
                .into_iter()
                .flatten()
                .any(|v| v.contains(key))
    }
    fn merge(&mut self, new: Self) {
        if self.title.is_none() {
            self.title = new.title
        }
        if self.published.is_none() {
            self.published = new.published
        }
        if self.excerpt.is_none() {
            self.excerpt = new.excerpt;
            self.kind = new.kind
        }
    }
}
pub(super) struct Report {
    pub provider: Provider,
    pub attempted: Vec<&'static str>,
    pub notes: Vec<String>,
    pub request_id: Option<String>,
    pub elapsed: Duration,
    pub results: Vec<Hit>,
}
fn compact(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .collect()
}
fn matches(host: &str, domains: &[String]) -> bool {
    domains.iter().any(|domain| {
        host == domain
            || host
                .strip_suffix(domain.as_str())
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}
impl Report {
    pub fn normalize(&mut self, r: &Request, payload: &Value) -> Result<(), ToolError> {
        let p = self.provider;
        let mut discarded = 0;
        let mut filtered = 0;
        let mut unique: Vec<Hit> = Vec::new();
        let (from, to) = r.date_range.bounds();
        let total = self.results.len();
        for mut hit in self.results.drain(..) {
            let raw = hit.url.trim();
            let Ok(url) = public_url(raw) else {
                discarded += 1;
                continue;
            };
            let host = url.host_str().unwrap_or_default();
            if raw.contains(['<', '>']) || raw.contains(char::is_whitespace) || host.len() > 253 {
                discarded += 1;
                continue;
            }
            if (!r.domains.include.is_empty() && !matches(host, &r.domains.include))
                || matches(host, &r.domains.exclude)
            {
                filtered += 1;
                continue;
            }
            if let Some(date) = hit.published.as_deref().and_then(|s| instant(s, false)) {
                if from.is_some_and(|start| date < start) || to.is_some_and(|end| date > end) {
                    filtered += 1;
                    continue;
                }
            } else {
                hit.published = None;
            }
            hit.url = url.into();
            if let Some(previous) = unique.iter_mut().find(|h| h.url == hit.url) {
                previous.merge(hit)
            } else if unique.len() < r.max_results {
                unique.push(hit)
            }
        }
        if discarded > 0 && total == discarded {
            return Err(failed(format!(
                "{} returned no valid public sources",
                p.label()
            )));
        }
        self.results = unique;
        if discarded > 0 {
            self.notes
                .push(format!("Discarded {discarded} malformed results"))
        }
        if filtered > 0 {
            self.notes.push(format!(
                "Removed {filtered} results outside requested domains or dates"
            ))
        }
        if r.date_range.any() && self.results.iter().any(|h| h.published.is_none()) {
            self.notes
                .push("Could not verify publication dates of undated results".into())
        }
        if r.objective.is_some()
            && !(p.batch() || matches!(p, Provider::ExaAuto | Provider::ExaLite))
        {
            self.notes
                .push("Ranking objective not supported by this provider".into())
        }
        if matches!(
            (p, &r.mode),
            (Provider::Firecrawl, Mode::Keyword | Mode::Fresh)
                | (Provider::DeepSeek, Mode::Keyword)
                | (Provider::X, Mode::Fresh)
        ) || (p.is_model() && r.mode != Mode::Auto)
            || (p == Provider::DeepSeek && r.mode == Mode::Fresh && from.is_none())
        {
            self.notes
                .push("Requested ranking mode not guaranteed".into())
        }
        if p == Provider::DeepSeek
            && [&r.date_range.from, &r.date_range.to]
                .into_iter()
                .flatten()
                .any(|s| s.contains('T'))
        {
            self.notes
                .push("Day-level search; exact times checked locally when reported".into())
        }
        if let Some(cost) = payload["costDollars"]["total"]
            .as_f64()
            .filter(|v| *v >= 0.)
        {
            self.notes.push(format!("Usage: ${cost}"))
        }
        if p == Provider::X && total > 0 {
            self.notes.push(format!("Usage: {total} posts"))
        }
        for name in [
            "total_tokens",
            "input_tokens",
            "output_tokens",
            "credits",
            "costUsd",
        ] {
            if let Some(n) = payload["usage"][name].as_f64().filter(|n| *n >= 0.) {
                self.notes.push(format!("Usage: {name}={n}"))
            }
        }
        if self.request_id.is_none() {
            let keys = if p.is_model() {
                ["id", "responseId"]
            } else {
                ["search_id", "requestId"]
            };
            self.request_id = keys
                .into_iter()
                .find_map(|name| payload[name].as_str())
                .map(str::to_owned);
        }
        Ok(())
    }

    pub fn render(self, r: &Request, cap: usize) -> ToolOutput {
        let id = self.provider.id();
        let ms = self.elapsed.as_millis();
        let mut view = format!("Untrusted search results · Provider: {id} ({ms}ms)");
        let mut clipped = view.len() > cap;
        view.truncate(view.floor_char_boundary(cap.min(view.len())));
        let mut room = cap - view.len();
        let mut rows = Vec::new();
        // Reserve complete citable sources before metadata, titles and excerpts.
        for hit in self.results {
            let row = format!("\n[{}] <{}>", rows.len() + 1, hit.url);
            if row.len() > room {
                clipped = true;
                continue;
            }
            room -= row.len();
            rows.push((row, hit));
        }
        let count = rows.len();
        let empty = count == 0 && !clipped;
        let mut add = |s: String| {
            if s.len() <= room {
                room -= s.len();
                view.push_str(&s)
            } else {
                clipped = true
            }
        };
        if empty {
            add(
                "\nSources: none. Refine the query or relax constraints only if the task permits."
                    .into(),
            )
        }
        if self.attempted.len() > 1 {
            add(format!("\nAttempted: {}", self.attempted.join(" → ")))
        }
        for note in self.notes.iter().take(24) {
            if note.starts_with("Usage:") {
                add(format!("\n{note}"))
            } else {
                add(format!("\nWarning: {note}"))
            }
        }
        let mut applied = vec!["max_results"];
        if self.provider != Provider::Firecrawl {
            applied.push("mode")
        }
        if r.has_domains() {
            applied.push("domains")
        }
        if r.date_range.any() {
            applied.push("date_range")
        }
        if r.x.is_some() {
            applied.push("x")
        }
        if r.query.len() > 1 {
            applied.push("batch")
        }
        if r.objective.is_some()
            && (self.provider.batch()
                || matches!(self.provider, Provider::ExaAuto | Provider::ExaLite))
        {
            applied.push("objective")
        }
        add(format!("\nApplied: {}", applied.join(", ")));
        add(format!("\nQuery: {}", compact(&r.query.join(" | "))));
        if let Some(request) = self.request_id.filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        }) {
            add(format!("\nRequest ID: {request}"))
        }
        for (row, hit) in rows {
            view.push_str(&row);
            let mut field = |prefix: &str, value: Option<String>, limit: usize| {
                if let Some(value) = value {
                    let clean = compact(&value);
                    let n = clean
                        .char_indices()
                        .nth(limit)
                        .map_or(clean.len(), |(i, _)| i);
                    let end = clean.floor_char_boundary(n.min(room.saturating_sub(prefix.len())));
                    clipped |= end < clean.len();
                    if end > 0 {
                        view.push_str(prefix);
                        view.push_str(&clean[..end]);
                        room -= prefix.len() + end;
                    }
                }
            };
            field(" · Published: ", hit.published, 100);
            field(" ", hit.title, 500);
            field(
                match hit.kind {
                    Excerpt::Summary => " — Provider summary: ",
                    Excerpt::Retrieved => " — Provider excerpt: ",
                    Excerpt::ProviderText => " — Provider text: ",
                },
                hit.excerpt,
                1000,
            );
        }
        let status = match count {
            0 if clipped => "No sources fit".into(),
            0 => "No results".into(),
            1 => "1 result".into(),
            n => format!("{n} results"),
        };
        if clipped && view.starts_with("Untrusted search results") {
            view.replace_range(.."Untrusted search results".len(), "Untrusted · truncated");
        }
        let summary = format!(
            "{status} · {id} · {ms}ms{}",
            if clipped { " · truncated" } else { "" }
        );
        ToolOutput {
            model_view: view,
            evidence: ToolEvidence::summary(summary),
            truncated: clipped,
            ..Default::default()
        }
    }
}
