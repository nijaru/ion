use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use reqwest::{
    Response, StatusCode,
    header::{HeaderMap, RETRY_AFTER},
};
use serde_json::Value;

use super::{Endpoint, RequestAuth};
use crate::{
    WireError,
    codec::{
        context_overflow,
        failure::{Kind, kind, retry_date, retry_delay},
        image_unsupported, throttled,
    },
};

const DIAGNOSTIC_BYTES: usize = 4096;
const ERROR_BODY_BYTES: usize = 16 * 1024;
const DIAGNOSTIC_CHARS: usize = 512;

#[derive(Clone, Default)]
pub(super) struct Secrets(Arc<[String]>);

impl Secrets {
    pub(super) fn new(ep: &Endpoint) -> Self {
        let mut vals: Vec<_> = ep.api_key.iter().cloned().collect();
        for (_, val) in ep.base_url.query_pairs() {
            let mut encoded = url::form_urlencoded::Serializer::new(String::new());
            encoded.append_pair("", &val);
            vals.push(encoded.finish()[1..].to_owned());
            vals.push(val.into_owned());
        }
        if let Some(q) = ep.base_url.query() {
            vals.extend(
                q.split('&')
                    .filter_map(|s| s.split_once('=').map(|(_, v)| v.to_owned())),
            );
        }
        Self::with_headers(vals, &ep.headers)
    }

    pub(super) fn with_auth(&self, auth: &RequestAuth) -> Self {
        let mut vals = self.0.to_vec();
        if let Some(token) = &auth.bearer {
            vals.push(token.clone());
            vals.push(token.trim().to_owned());
        }
        Self::with_headers(vals, &auth.headers)
    }

    fn with_headers(mut vals: Vec<String>, headers: &[(String, String)]) -> Self {
        for (name, val) in headers {
            vals.push(val.clone());
            vals.push(val.trim().to_owned());
            if name.eq_ignore_ascii_case("authorization")
                && let Some((_, token)) = val.trim().split_once(' ')
            {
                vals.push(token.trim().to_owned());
            }
        }
        vals.retain(|s| !s.is_empty());
        // A capped JSON body can lose its closing delimiters and reach redaction as raw text.
        let escaped: Vec<_> = vals
            .iter()
            .filter_map(|s| {
                let json = serde_json::to_string(s).ok()?;
                let inner = json.get(1..json.len() - 1)?;
                (inner != s).then(|| inner.to_owned())
            })
            .collect();
        vals.extend(escaped);
        vals.sort_unstable();
        vals.dedup();
        Self(vals.into())
    }

    fn diagnostic(&self, msg: &str) -> String {
        self.diagnostic_to(msg, msg.len())
    }

    fn diagnostic_to(&self, msg: &str, end: usize) -> String {
        // Match beyond the display window so a credential crossing its edge is still hidden.
        let end = msg.floor_char_boundary(DIAGNOSTIC_BYTES.min(end));
        let mut mask = None;
        for s in self.0.iter() {
            let find = memchr::memmem::Finder::new(s.as_bytes());
            let bytes = &msg.as_bytes()[..msg.len().min(end.saturating_add(s.len()))];
            let mut pos = 0;
            let mut covered = 0;
            while pos < end {
                let Some(i) = find
                    .find(&bytes[pos..])
                    .map(|i| pos + i)
                    .filter(|&i| i < end)
                else {
                    break;
                };
                let stop = (i + s.len()).min(end);
                mask.get_or_insert_with(|| vec![false; end])[i.max(covered)..stop].fill(true);
                covered = stop;
                pos = i + 1;
            }
        }
        let mut out = String::new();
        let mut redacting = false;
        const MARK: &str = "[redacted]";
        let mut n = 0;
        for (i, c) in msg[..end].char_indices() {
            let hidden = mask.as_ref().is_some_and(|m| m[i]);
            if hidden && !redacting {
                if n + MARK.len() > DIAGNOSTIC_CHARS {
                    break;
                }
                out.push_str(MARK);
                n += MARK.len();
            } else if !hidden && !c.is_control() {
                if n == DIAGNOSTIC_CHARS {
                    break;
                }
                out.push(c);
                n += 1;
            }
            redacting = hidden;
        }
        out
    }

    pub(super) fn error(&self, err: WireError) -> WireError {
        self.stream_error(err, "")
    }

    pub(super) fn stream_error(&self, mut err: WireError, id: &str) -> WireError {
        let msg = match &mut err {
            WireError::ConnectionRefused(msg)
            | WireError::Auth(msg)
            | WireError::Unauthorized(msg)
            | WireError::RateLimit { msg, .. }
            | WireError::ContextOverflow(msg)
            | WireError::UnsupportedImage(msg)
            | WireError::PreviousResponseNotFound(msg)
            | WireError::InvalidRequest(msg)
            | WireError::TruncatedStream(msg)
            | WireError::Protocol(msg)
            | WireError::Codec(msg)
            | WireError::Transport(msg) => msg,
        };
        *msg = self.diagnostic(msg);
        msg.push_str(id);
        err
    }
}

fn should_retry(h: &HeaderMap) -> Option<bool> {
    match h.get("x-should-retry")?.to_str().ok()?.trim() {
        s if s.eq_ignore_ascii_case("true") => Some(true),
        s if s.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

pub(super) fn retry_after(h: &HeaderMap, now: SystemTime) -> Option<u64> {
    if should_retry(h) == Some(false) {
        return None;
    }
    let numeric = |s: &str, scale: f64| {
        let n: f64 = s.parse().ok()?;
        (n.is_finite() && n >= 0.0).then(|| (n * scale).ceil() as u64)
    };
    if let Some(n) = h
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| numeric(s.trim(), 1.0))
    {
        return Some(n);
    }
    let s = h.get(RETRY_AFTER)?.to_str().ok()?.trim();
    numeric(s, 1000.0).or_else(|| retry_date(s, now))
}

async fn body(resp: &mut Response, buf: &mut Vec<u8>) -> bool {
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let left = ERROR_BODY_BYTES - buf.len();
                buf.extend_from_slice(&chunk[..chunk.len().min(left)]);
                if chunk.len() >= left {
                    return false;
                }
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

pub(super) fn request_id(headers: &HeaderMap, secrets: &Secrets) -> String {
    let id = ["x-request-id", "request-id", "openai-request-id", "cf-ray"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .find(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        });
    id.map_or_else(String::new, |id| {
        let id = secrets.diagnostic_to(id, 128);
        format!(" (request ID: {id})")
    })
}

pub(super) async fn status(mut resp: Response, secrets: &Secrets, wait: Duration) -> WireError {
    let status = resp.status();
    let id = request_id(resp.headers(), secrets);
    if status.is_redirection() {
        return WireError::InvalidRequest(format!("provider redirect refused (HTTP {status}){id}"));
    }
    let hint = should_retry(resp.headers());
    let retry = retry_after(resp.headers(), SystemTime::now());
    let mut buf = Vec::new();
    let complete = tokio::time::timeout(wait, body(&mut resp, &mut buf))
        .await
        .unwrap_or_default();
    let raw = String::from_utf8_lossy(&buf);
    let val: Value = serde_json::from_slice(&buf).unwrap_or_default();
    let err = &val["error"];
    let kind = [kind(err), kind(&val)].into_iter().flatten().min();
    let parsed = err["message"]
        .as_str()
        .or_else(|| err.as_str())
        .or_else(|| val["message"].as_str());
    let text = parsed.unwrap_or(&raw);
    let retry = retry_delay(&val, retry_delay(err, retry)).or_else(|| {
        (status.as_u16() == 429 || status.as_u16() == 529)
            .then(|| crate::codec::failure::advice(text))
            .flatten()
    });
    let fields = [
        err["code"].as_str(),
        err["type"].as_str(),
        val["code"].as_str(),
        Some(text),
    ];
    let overflow = !fields.into_iter().flatten().any(throttled)
        && fields.into_iter().flatten().any(context_overflow);
    let unsupported = image_unsupported(text);
    let text = if complete || parsed.is_some() {
        secrets.diagnostic(text)
    } else {
        // Hide any suffix that could start a partial secret, including a split UTF-8 character.
        let lookahead = secrets
            .0
            .iter()
            .map(|s| s.len().saturating_add(3))
            .max()
            .unwrap_or_default();
        let end = raw.floor_char_boundary(raw.len().saturating_sub(lookahead));
        secrets.diagnostic_to(&raw, end)
    };
    let msg = if text.trim().is_empty() {
        format!("HTTP {status}{id}")
    } else {
        format!("HTTP {status}: {}{id}", text.trim())
    };
    let raw = raw.to_ascii_lowercase();
    match status.as_u16() {
        401 => WireError::Unauthorized(msg),
        403 => WireError::Auth(msg),
        _ if kind == Some(Kind::Auth) => WireError::Auth(msg),
        _ if kind == Some(Kind::Quota) => {
            WireError::InvalidRequest(format!("provider quota or plan limit: {msg}"))
        }
        _ if kind == Some(Kind::Stale) => WireError::PreviousResponseNotFound(msg),
        _ if kind == Some(Kind::Overflow) => WireError::ContextOverflow(msg),
        400 | 415 | 422 | 500 | 501 if unsupported => WireError::UnsupportedImage(msg),
        400 | 413 | 422 | 500
            if overflow
                || (status == StatusCode::PAYLOAD_TOO_LARGE
                    && complete
                    && raw.trim().is_empty()) =>
        {
            WireError::ContextOverflow(msg)
        }
        400 | 404 | 405 | 413 | 422 => WireError::InvalidRequest(msg),
        429 if kind.is_none()
            && [
                "insufficient_quota",
                "billing",
                "quota exceeded",
                "out of budget",
                "usage_limit_reached",
                "gousagelimiterror",
                "freeusagelimiterror",
            ]
            .iter()
            .any(|p| raw.contains(p)) =>
        {
            WireError::InvalidRequest(msg)
        }
        _ if hint == Some(false) => WireError::InvalidRequest(msg),
        429 | 529 => WireError::RateLimit {
            retry_after_ms: retry,
            msg,
        },
        _ if [
            "overloaded",
            "server_busy",
            "at capacity",
            "too many requests",
        ]
        .iter()
        .any(|p| raw.contains(p)) =>
        {
            WireError::RateLimit {
                retry_after_ms: retry,
                msg,
            }
        }
        code if crate::codec::failure::is_transient_status(u64::from(code)) => {
            transient(msg, retry)
        }
        _ if hint == Some(true) => transient(msg, retry),
        _ => WireError::InvalidRequest(msg),
    }
}

fn transient(msg: String, retry_after_ms: Option<u64>) -> WireError {
    if retry_after_ms.is_some() {
        WireError::RateLimit {
            retry_after_ms,
            msg,
        }
    } else {
        WireError::Transport(msg)
    }
}
