//! A response can be billable even if it contains no usable evidence. Keep
//! diagnostics independent of source parsing, including on failed SSE events.
use super::{Account, Limits, Provider, ToolError, failed, native, quota_note, refusal};
use reqwest::{Request, Response, StatusCode, header::HeaderValue};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

pub(in crate::web) fn retry_note(delay: Duration) -> String {
    if delay == Duration::MAX {
        return "reset unknown".into();
    }
    format!("retry in {}s", delay.as_nanos().div_ceil(1_000_000_000))
}

pub(in crate::web) enum Reply {
    Evidence(Value),
    Refused(&'static str),
}

pub(in crate::web) struct Metadata {
    provider: Provider,
    status: Option<StatusCode>,
    secrets: Vec<HeaderValue>,
    request_id: Option<String>,
    quota: Option<String>,
    retry: Option<Duration>,
    usage: Usage,
}

// Presence, not a positive amount, is the fallback veto. Keep at most one
// numeric value per known field, even across multiple stream events. Never
// echo strings from a usage object or mistake source text for diagnostics.
#[derive(Default)]
struct Usage {
    reported: bool,
    cost_usd: Option<serde_json::Number>,
    fields: BTreeMap<String, String>,
}

impl Usage {
    fn record(&mut self, value: &Value, deep: bool) {
        match value {
            Value::Array(items) if deep => {
                for item in items {
                    self.record(item, true);
                }
            }
            Value::Object(fields) => {
                for (name, v) in fields {
                    match name.as_str() {
                        "usage" | "usageMetadata" | "billing" | "webSearchQueries"
                        | "billedUnit" | "billed_unit" => self.reported = true,
                        "costDollars" | "cost_dollars" => {
                            self.reported = true;
                            if let Some(n) = amount(&v["total"]).or_else(|| amount(v)) {
                                self.cost_usd = Some(n.clone());
                                self.fields.insert(name.clone(), format!("${n}"));
                            }
                        }
                        "input_tokens"
                        | "output_tokens"
                        | "total_tokens"
                        | "prompt_tokens"
                        | "completion_tokens"
                        | "cache_creation_input_tokens"
                        | "cache_read_input_tokens"
                        | "inputTokens"
                        | "outputTokens"
                        | "totalTokens"
                        | "promptTokenCount"
                        | "candidatesTokenCount"
                        | "totalTokenCount"
                        | "credits"
                        | "creditsUsed"
                        | "credits_used"
                        | "costUsd"
                        | "cost_usd"
                        | "cost"
                        | "billedUnits"
                        | "billed_units"
                        | "searchQueries"
                        | "web_search_requests" => {
                            self.reported = true;
                            if let Some(n) = amount(v) {
                                if matches!(name.as_str(), "costUsd" | "cost_usd") {
                                    self.cost_usd = Some(n.clone());
                                }
                                self.fields.insert(name.clone(), format!("{name}={n}"));
                            }
                        }
                        _ => (),
                    }
                    // Refusals may tuck billing into any nested error detail.
                    // On success, don't interpret fields on search hits as usage.
                    if deep || matches!(name.as_str(), "usage" | "usageMetadata" | "billing") {
                        self.record(v, true);
                    }
                }
            }
            _ => (),
        }
    }
}

fn amount(value: &Value) -> Option<&serde_json::Number> {
    value
        .as_number()
        .filter(|n| n.as_f64().is_some_and(|v| v >= 0.))
}

impl Metadata {
    pub fn new(provider: Provider, request: &Request) -> Self {
        Self {
            provider,
            status: None,
            secrets: request
                .headers()
                .values()
                .filter(|v| v.is_sensitive())
                .cloned()
                .collect(),
            request_id: None,
            quota: None,
            retry: None,
            usage: Usage::default(),
        }
    }

    pub fn reflected(&self, mut contains: impl FnMut(&str) -> bool) -> bool {
        self.secrets
            .iter()
            .filter_map(|v| std::str::from_utf8(v.as_bytes()).ok())
            .any(|v| {
                let key = v.strip_prefix("Bearer ").unwrap_or(v).trim();
                !key.is_empty() && contains(key)
            })
    }

    fn id(&mut self, value: &str) {
        if self.request_id.is_none()
            && !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        {
            self.request_id = Some(value.to_owned());
        }
    }

    pub fn request_id(&self) -> Result<Option<&str>, ToolError> {
        if let Some(id) = &self.request_id
            && self.reflected(|key| id.contains(key))
        {
            return Err(failed("Unsafe search response"));
        }
        Ok(self.request_id.as_deref())
    }

    pub fn headers(&mut self, response: &Response, limits: &Limits, account: &Account) {
        let status = response.status();
        let headers = response.headers();
        self.status = Some(status);
        self.retry = limits.observe(self.provider, account, status.as_u16(), headers);
        self.quota = quota_note(headers);
        // Presence alone vetoes fallback. Never echo a raw billing header.
        self.usage.reported |= headers.keys().any(|name| {
            matches!(
                name.as_str(),
                "x-usage"
                    | "x-billing"
                    | "x-cost"
                    | "x-cost-usd"
                    | "x-credits-used"
                    | "x-billed-units"
            )
        });
        for name in [
            "x-request-id",
            "request-id",
            "x-brave-request-id",
            "x-openai-request-id",
            "x-goog-request-id",
        ] {
            if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
                self.id(value);
            }
        }
    }

    pub fn record(&mut self, root: &Value) {
        self.usage
            .record(root, self.status.is_some_and(|s| !s.is_success()));
        // OpenRouter reports USD in usage.cost. Don't infer a currency from
        // other providers' unqualified cost or credit counters.
        if self.provider == Provider::OpenRouter
            && let Some(n) = amount(&root["usage"]["cost"])
        {
            self.usage.cost_usd = Some(n.clone());
        }
        let ids: &[&str] = match self.provider {
            Provider::DeepSeek => &["id", "responseId", "search_id", "requestId"],
            p if native::Adapter::model(p).is_some() => &["id", "responseId"],
            _ => &["search_id", "requestId"],
        };
        for &name in ids {
            if let Some(value) = root[name].as_str() {
                self.id(value);
            }
        }
        if let Some(count) = native::search_count(self.provider, root) {
            self.usage.reported = true;
            self.usage
                .fields
                .insert("web_search_requests".into(), count);
        }
    }

    pub fn decode(&mut self, body: &[u8], streams: bool) -> Result<Reply, ToolError> {
        let status = self
            .status
            .ok_or_else(|| failed("missing response status"))?;
        let start = body.trim_ascii_start();
        if streams
            && !start.starts_with(b"{")
            && (status.is_success() || start.starts_with(b"data:") || start.starts_with(b"event:"))
        {
            let payload = native::decode(body, self)?;
            if status.is_success() {
                return Ok(Reply::Evidence(payload));
            }
            // A completed stream is not evidence of a pre-dispatch refusal.
            return Err(failed("unexpected stream on HTTP error"));
        }
        match serde_json::from_slice::<Value>(body) {
            Ok(payload) => {
                self.record(&payload);
                if status.is_success() {
                    return Ok(Reply::Evidence(payload));
                }
                if !payload.is_object() && self.provider != Provider::Firecrawl {
                    return Err(failed("malformed response"));
                }
            }
            // Only keyless Firecrawl can use status alone on an unreadable body.
            Err(_) if !status.is_success() && self.provider == Provider::Firecrawl => {}
            Err(_) => return Err(failed("malformed response")),
        }
        let reason = refusal(self.provider, status.as_u16()).or_else(|| {
            (self.provider == Provider::Firecrawl && status.is_server_error())
                .then_some("keyless service outage")
        });
        match reason {
            Some(reason) if !self.usage.reported => Ok(Reply::Refused(reason)),
            _ => Err(failed(reason.unwrap_or("provider request failed"))),
        }
    }

    pub fn cost_usd(&self) -> Option<&serde_json::Number> {
        self.usage.cost_usd.as_ref()
    }

    pub fn retry_warning(&self) -> Option<String> {
        self.retry.map(retry_note)
    }

    pub fn usage_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.usage.fields.is_empty() {
            let values = self
                .usage
                .fields
                .values()
                .map(String::as_str)
                .collect::<Vec<_>>();
            notes.push(format!("Usage: {}", values.join(", ")));
        } else if self.usage.reported {
            notes.push("Usage: reported (details unavailable)".into());
        }
        notes.extend(self.quota.clone());
        notes
    }

    pub fn summary(&self, reason: &str, terminal: bool) -> String {
        let mut fields = vec![reason.to_owned()];
        if let Some(status) = self.status {
            fields.push(format!("HTTP {status}"));
        }
        fields.extend(self.usage_notes());
        fields.extend(self.retry_warning());
        if let Ok(Some(id)) = self.request_id() {
            fields.push(format!("Request ID: {id}"));
        }
        if terminal {
            if self.usage.fields.is_empty() && self.provider != Provider::Firecrawl {
                fields.push("uncertain billing".into());
            }
            fields.push("no safe fallback".into());
        }
        format!("{}: {}", self.provider.id(), fields.join("; "))
    }
}
