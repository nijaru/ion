//! Google REST/gRPC error details shared by the HTTP and SSE paths.
use std::sync::LazyLock;

use regex::Regex;

use super::{
    HeaderValue, ProviderError, ProviderErrorKind, Value, classify_status_error, retry_delay_digits,
};

const MAX_DIAGNOSTIC_CHARS: usize = 500;

#[derive(Default)]
pub(super) struct GeminiDiagnostics {
    credential: Option<HeaderValue>,
    retry_after_ms: Option<u64>,
    omit_detail: bool,
}

impl GeminiDiagnostics {
    pub(super) fn new(
        credential: Option<HeaderValue>,
        retry_after_ms: Option<u64>,
        disclose: bool,
    ) -> Self {
        Self {
            credential,
            retry_after_ms,
            omit_detail: !disclose,
        }
    }

    pub(super) fn error(
        &self,
        http_status: Option<u16>,
        envelope: Option<&Value>,
    ) -> ProviderError {
        let error = envelope
            .and_then(|value| value.get("error"))
            .filter(|value| value.is_object());
        let rpc_status = error.and_then(|error| error["status"].as_str());
        let status = http_status.or_else(|| {
            error
                .and_then(|error| error["code"].as_u64())
                .filter(|code| (400..=599).contains(code))
                .map(|code| code as u16)
                .or_else(|| rpc_status.and_then(rpc_http_status))
        });
        let details = error
            .and_then(|error| error["details"].as_array())
            .map_or(&[][..], Vec::as_slice);
        let kind = match status {
            Some(429) if details.iter().any(exhausted_quota) => ProviderErrorKind::Quota,
            Some(429) => ProviderErrorKind::RateLimited,
            Some(status) => classify_status_error(status, envelope),
            None => ProviderErrorKind::Unknown,
        };
        let mut message = match http_status {
            Some(status) if (200..=299).contains(&status) => {
                format!("Gemini returned JSON instead of an event stream (HTTP {status})")
            }
            Some(status) => format!("Gemini returned HTTP {status}"),
            None => status.map_or_else(
                || "Gemini stream error".into(),
                |status| format!("Gemini stream error (code {status})"),
            ),
        };
        match kind {
            ProviderErrorKind::Quota => message.push_str(" (quota or billing limit reached)"),
            ProviderErrorKind::RateLimited => message.push_str(" (rate limited)"),
            _ => {}
        }
        self.append_detail(
            &mut message,
            rpc_status,
            error.and_then(|error| error["message"].as_str()),
        );
        let retry_after_ms = if matches!(
            kind,
            ProviderErrorKind::RateLimited
                | ProviderErrorKind::Overloaded
                | ProviderErrorKind::Server
                | ProviderErrorKind::Timeout
        ) {
            // Both hints are minimum delays. The retry owner declines waits
            // beyond its budget, so never shorten a provider-supplied delay.
            details
                .iter()
                .filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.RetryInfo")
                .filter_map(|detail| parse_retry_delay(detail["retryDelay"].as_str()?))
                .chain(self.retry_after_ms)
                .max()
        } else {
            None
        };
        if let Some(delay_ms) = retry_after_ms {
            message.push_str(&format!(". Retry after {delay_ms} ms"));
        }
        ProviderError {
            kind,
            message,
            retry_after_ms,
        }
    }

    pub(super) fn append_detail(
        &self,
        message: &mut String,
        reason: Option<&str>,
        description: Option<&str>,
    ) {
        if self.omit_detail {
            message.push_str("; gateway error details withheld");
            return;
        }
        let key = self
            .credential
            .as_ref()
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok());
        if let Some(reason) = reason {
            let reason = if !reason.is_empty()
                && reason.len() <= 64
                && reason
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_uppercase())
                && reason
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                && key.is_none_or(|key| !reason.contains(key))
            {
                reason
            } else {
                "unrecognized reason"
            };
            message.push_str(": ");
            message.push_str(reason);
        }
        if let Some(description) = description {
            let detail = diagnostic_text(description, key);
            if !detail.is_empty() {
                message.push_str(": ");
                message.push_str(&detail);
            }
        }
    }
}

fn diagnostic_text(text: &str, key: Option<&str>) -> String {
    static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix) \S*:// | \b(?:www\.|mailto:|data:|bearer\s+)
            | \b(?:[\w]+(?:-[\w]+)+|authorization|cookie|host|referer|key|api[_ ]?key|
                   token|access[_ ]?token|refresh[_ ]?token|client[_ ]?secret|password|secret)
                   [\x22']?\s*[:=]
            | \b(?:AIza[\w-]{20,}|ya29\.[\w-]+) | \{",
        )
        .expect("valid sensitive diagnostic pattern")
    });
    static CONTROLS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("valid control pattern"));

    // Discard the suffix from the first sensitive field. Google can include
    // multi-line values, multiple headers, or a serialized inner response.
    let key = key.filter(|key| !key.is_empty());
    let raw_key_start = key.and_then(|key| text.find(key));
    let text = &text[..raw_key_start.unwrap_or(text.len())];
    let single_line = text.replace(char::is_whitespace, " ");
    let controls_removed = CONTROLS.replace_all(&single_line, "");
    let redaction_start = SENSITIVE
        .find(&controls_removed)
        .map(|m| m.start())
        .into_iter()
        .chain(key.and_then(|key| controls_removed.find(key)))
        .min();
    let prefix = controls_removed[..redaction_start.unwrap_or(controls_removed.len())].trim();
    let mut detail: String = prefix.chars().take(MAX_DIAGNOSTIC_CHARS).collect();
    if (raw_key_start.is_some() || redaction_start.is_some())
        && detail.chars().count() + " [redacted]".len() <= MAX_DIAGNOSTIC_CHARS
    {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str("[redacted]");
    }
    detail
}

fn rpc_http_status(status: &str) -> Option<u16> {
    Some(match status {
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => 400,
        "UNAUTHENTICATED" => 401,
        "PERMISSION_DENIED" => 403,
        "NOT_FOUND" => 404,
        "ALREADY_EXISTS" | "ABORTED" => 409,
        "RESOURCE_EXHAUSTED" => 429,
        "INTERNAL" | "DATA_LOSS" => 500,
        "UNAVAILABLE" => 503,
        "DEADLINE_EXCEEDED" => 504,
        _ => return None,
    })
}

fn exhausted_quota(detail: &Value) -> bool {
    // A QuotaFailure or QUOTA_EXCEEDED alone also describes rolling limits.
    // Require a daily bucket, a disabled (zero) limit, or a billing reason.
    match detail["@type"].as_str() {
        Some("type.googleapis.com/google.rpc.ErrorInfo") => {
            matches!(
                detail["reason"].as_str(),
                Some(
                    "BILLING_DISABLED"
                        | "BILLING_ACCOUNT_DISABLED"
                        | "BILLING_NOT_ENABLED"
                        | "BILLING_HARD_LIMIT_REACHED"
                        | "DAILY_LIMIT_EXCEEDED"
                        | "DAILY_QUOTA_EXCEEDED"
                )
            ) || daily_quota(&detail["metadata"]["quota_limit"])
                || daily_quota(&detail["metadata"]["quota_metric"])
                || zero_quota(&detail["metadata"]["quota_limit_value"])
        }
        Some("type.googleapis.com/google.rpc.QuotaFailure") => {
            detail["violations"].as_array().is_some_and(|violations| {
                violations.iter().any(|violation| {
                    daily_quota(&violation["quotaId"])
                        || daily_quota(&violation["quotaMetric"])
                        || daily_quota(&violation["description"])
                        || zero_quota(&violation["quotaValue"])
                })
            })
        }
        _ => false,
    }
}

fn daily_quota(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        let text = text.to_ascii_lowercase();
        ["perday", "per day", "per_day", "per-day", "daily"]
            .iter()
            .any(|period| text.contains(period))
    })
}

fn zero_quota(value: &Value) -> bool {
    value.as_u64() == Some(0) || value.as_str() == Some("0")
}

fn parse_retry_delay(delay: &str) -> Option<u64> {
    // Protobuf Duration JSON uses seconds and up to nine decimal places.
    let delay = delay.strip_suffix('s')?;
    let (seconds, fraction) = delay.split_once('.').unwrap_or((delay, "0"));
    let ms = retry_delay_digits(seconds)?.saturating_mul(1000);
    if fraction.len() > 9 {
        return None;
    }
    let nanos = retry_delay_digits(fraction)? * 10_u64.pow(9 - fraction.len() as u32);
    Some(ms.saturating_add(nanos.div_ceil(1_000_000)))
}
