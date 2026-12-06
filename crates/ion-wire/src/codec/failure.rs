use serde_json::Value;

use super::{context_overflow, image_unsupported, throttled};
use crate::WireError;

// A terminal code wins over a generic type such as rate_limit_error.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Quota,
    Auth,
    Stale,
    Overflow,
    Rate,
    Exhausted,
    Transient,
}

pub(crate) fn kind(err: &Value) -> Option<Kind> {
    let codes = codes(err);
    use Kind::*;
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
            "RESOURCE_EXHAUSTED" => Some(Exhausted),
            "server_error"
            | "internal_error"
            | "service_unavailable"
            | "UNAVAILABLE"
            | "INTERNAL" => Some(Transient),
            _ => None,
        })
        .min()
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
        Some(Kind::Quota) => {
            WireError::InvalidRequest(format!("provider quota or plan limit: {msg}"))
        }
        Some(Kind::Auth) => WireError::Auth(msg),
        Some(Kind::Stale) => WireError::PreviousResponseNotFound(msg),
        Some(Kind::Overflow) => WireError::ContextOverflow(msg),
        // Gemini uses RESOURCE_EXHAUSTED for both context overflow and throttling.
        Some(Kind::Exhausted) if overflow(err, &msg) => WireError::ContextOverflow(msg),
        Some(kind @ (Kind::Rate | Kind::Exhausted | Kind::Transient)) => {
            let retry_after_ms = retry_after(err);
            if kind != Kind::Transient || retry_after_ms.is_some() {
                WireError::RateLimit {
                    retry_after_ms,
                    msg,
                }
            } else {
                WireError::Transport(msg)
            }
        }
        None if image_unsupported(&msg) => WireError::UnsupportedImage(msg),
        None if overflow(err, &msg) => WireError::ContextOverflow(msg),
        None => WireError::Protocol(msg),
    }
}

fn overflow(err: &Value, msg: &str) -> bool {
    let mut fields = codes(err).into_iter().chain([msg]);
    !fields.clone().any(throttled) && fields.any(context_overflow)
}

fn retry_after(err: &Value) -> Option<u64> {
    [
        ("retry_after_ms", 1.0),
        ("retry_after", 1000.0),
        ("resets_in_seconds", 1000.0),
    ]
    .into_iter()
    .find_map(|(key, scale)| {
        let val = &err[key];
        let n: f64 = val.as_f64().or_else(|| val.as_str()?.trim().parse().ok())?;
        (n.is_finite() && n >= 0.0).then(|| (n * scale).ceil().min(60_000.0) as u64)
    })
}
