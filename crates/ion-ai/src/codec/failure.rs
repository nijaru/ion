use serde_json::Value;

use super::{context_overflow, image_unsupported, throttled};
use crate::WireError;

pub(crate) fn is_transient_status(code: u64) -> bool {
    matches!(code, 408 | 409 | 500 | 502 | 503 | 504 | 520 | 524 | 529)
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Quota,
    Auth,
    Stale,
    Overflow,
    Rate,
    Transient,
}

fn rpc_details<'a>(err: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a Value> {
    err["details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |v| v["@type"] == kind)
}

pub(crate) fn kind(err: &Value) -> Option<Kind> {
    use Kind::*;
    // A burst limit and a longer allowance can fail together. A short
    // RetryInfo for the burst cannot restore an exhausted allowance.
    for violation in rpc_details(err, "type.googleapis.com/google.rpc.QuotaFailure")
        .filter_map(|detail| detail["violations"].as_array())
        .flatten()
    {
        let value = &violation["quotaValue"];
        let id = violation["quotaId"].as_str().unwrap_or_default();
        if value == "0"
            || value.as_u64() == Some(0)
            || ["PerDay", "PerWeek", "Per30Days", "PerMonth"]
                .iter()
                .any(|period| id.contains(period))
        {
            return Some(Quota);
        }
    }
    let codes = codes(err);
    codes
        .into_iter()
        .filter_map(|code| match code {
            "usage_not_included"
            | "insufficient_quota"
            | "credit_balance_exhausted"
            | "billing_hard_limit_reached"
            | "usage_limit_reached"
            | "workspace_member_usage_limit_reached"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded" => Some(Quota),
            "authentication_error"
            | "invalid_api_key"
            | "permission_error"
            | "UNAUTHENTICATED"
            | "PERMISSION_DENIED" => Some(Auth),
            "previous_response_not_found" => Some(Stale),
            "context_length_exceeded"
            | "context_window_exceeded"
            | "model_context_window_exceeded"
            | "request_too_large" => Some(Overflow),
            "rate_limit_error"
            | "rate_limit_exceeded"
            | "slow_down"
            | "overloaded_error"
            | "server_is_overloaded"
            | "policy_capacity_unavailable" => Some(Rate),
            // Gemini uses the same status for throttling and context overflow
            // in both HTTP errors and streaming error packets.
            "RESOURCE_EXHAUSTED" if overflow(err, err["message"].as_str().unwrap_or_default()) => {
                Some(Overflow)
            }
            "RESOURCE_EXHAUSTED" => Some(Rate),
            "server_error"
            | "upstream_stream_read_error"
            | "internal_error"
            | "service_unavailable"
            | "UNAVAILABLE"
            | "INTERNAL" => Some(Transient),
            _ => None,
        })
        .min()
        .or_else(|| match err["code"].as_u64()? {
            429 => Some(Rate),
            code if is_transient_status(code) => Some(Transient),
            _ => None,
        })
}

fn codes(err: &Value) -> [&str; 3] {
    ["code", "type", "status"].map(|key| err[key].as_str().unwrap_or_default())
}

pub(super) fn provider_error(err: &Value) -> WireError {
    let msg = err["message"]
        .as_str()
        .or_else(|| err.as_str())
        .unwrap_or("provider stream error")
        .to_owned();
    match kind(err) {
        Some(kind) => {
            let delay = retry_delay(err, None)
                .or_else(|| (kind == Kind::Rate).then(|| advice(&msg)).flatten());
            kind.error(msg, delay)
        }
        None if image_unsupported(&msg) => WireError::UnsupportedImage(msg),
        None if overflow(err, &msg) => WireError::ContextOverflow(msg),
        None => WireError::Protocol(msg),
    }
}

impl Kind {
    pub(crate) fn error(self, msg: String, retry_after_ms: Option<u64>) -> WireError {
        match self {
            Self::Quota => {
                WireError::InvalidRequest(format!("provider quota or plan limit: {msg}"))
            }
            Self::Auth => WireError::Auth(msg),
            Self::Stale => WireError::PreviousResponseNotFound(msg),
            Self::Overflow => WireError::ContextOverflow(msg),
            Self::Transient if retry_after_ms.is_none() => WireError::Transport(msg),
            Self::Rate | Self::Transient => WireError::RateLimit {
                retry_after_ms,
                msg,
            },
        }
    }
}

fn overflow(err: &Value, msg: &str) -> bool {
    let mut fields = codes(err).into_iter().chain([msg]);
    !fields.clone().any(throttled) && fields.any(context_overflow)
}

// google.rpc.RetryInfo specifies a minimum wait. Keep the longer delay
// when a proxy also supplies Retry-After, including across the retry cap.
pub(crate) fn retry_delay(err: &Value, prior: Option<u64>) -> Option<u64> {
    let minimum = rpc_details(err, "type.googleapis.com/google.rpc.RetryInfo")
        .filter_map(|v| duration_ms(v["retryDelay"].as_str()?))
        .max();
    prior.or_else(|| suggested_delay(err)).max(minimum)
}

fn suggested_delay(err: &Value) -> Option<u64> {
    let header = err["headers"].as_object().and_then(|headers| {
        let values = |name: &'static str| {
            headers
                .iter()
                .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, val)| val)
        };
        values("retry-after-ms")
            .filter_map(|v| delay(v, 1.0))
            .max()
            .or_else(|| values("retry-after").filter_map(header_delay).max())
    });
    header.or_else(|| {
        [
            ("retry_after_ms", 1.0),
            ("retry_after", 1000.0),
            ("resets_in_seconds", 1000.0),
        ]
        .into_iter()
        .find_map(|(key, scale)| delay(&err[key], scale))
    })
}

// Protobuf durations use seconds with up to nine fractional digits. Round
// sub-millisecond waits up without floating-point error at the cap.
fn duration_ms(s: &str) -> Option<u64> {
    let s = s.strip_suffix('s')?;
    let (seconds, nanos) = match s.split_once('.') {
        Some((seconds, fraction))
            if (1..=9).contains(&fraction.len())
                && fraction.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (
                seconds,
                fraction.parse::<u64>().ok()? * 10u64.pow(9 - fraction.len() as u32),
            )
        }
        Some(_) => return None,
        None => (s, 0),
    };
    if !seconds.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seconds
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(nanos.div_ceil(1_000_000))
}

fn header_delay(val: &Value) -> Option<u64> {
    let ms = delay(val, 1000.0);
    #[cfg(feature = "http")]
    let ms = ms.or_else(|| retry_date(val.as_str()?.trim(), std::time::SystemTime::now()));
    ms
}

#[cfg(feature = "http")]
pub(crate) fn retry_date(s: &str, now: std::time::SystemTime) -> Option<u64> {
    let wait = httpdate::parse_http_date(s)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(wait.as_millis().try_into().unwrap_or(u64::MAX))
}

fn delay(val: &Value, scale: f64) -> Option<u64> {
    millis(
        val.as_f64().or_else(|| val.as_str()?.trim().parse().ok())?,
        scale,
    )
}

fn millis(n: f64, scale: f64) -> Option<u64> {
    (n.is_finite() && n >= 0.0).then(|| (n * scale).ceil() as u64)
}

pub(crate) fn advice(msg: &str) -> Option<u64> {
    let msg = msg.to_ascii_lowercase();
    let (_, rest) = msg.split_once("try again in")?;
    let rest = rest.trim_start();
    let n = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    let unit = rest[n..].trim_start();
    let unit = &unit[..unit.bytes().take_while(u8::is_ascii_alphabetic).count()];
    let scale = match unit {
        "ms" | "millisecond" | "milliseconds" => 1.0,
        "s" | "second" | "seconds" => 1000.0,
        "m" | "min" | "minute" | "minutes" => 60_000.0,
        _ => return None,
    };
    millis(rest[..n].parse().ok()?, scale)
}
