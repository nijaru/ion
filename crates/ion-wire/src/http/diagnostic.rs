use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use reqwest::{
    Response, StatusCode,
    header::{HeaderMap, RETRY_AFTER},
};
use serde_json::Value;

use super::Endpoint;
use crate::{WireError, codec::context_overflow};

const DIAGNOSTIC_BYTES: usize = 4096;
const DIAGNOSTIC_CHARS: usize = 512;

#[derive(Clone, Default)]
pub(super) struct Secrets(Arc<[String]>);

impl Secrets {
    pub(super) fn new(ep: &Endpoint) -> Self {
        let mut vals: Vec<_> = ep.api_key.iter().cloned().collect();
        for (name, val) in &ep.headers {
            vals.push(val.clone());
            vals.push(val.trim().to_owned());
            if name.eq_ignore_ascii_case("authorization")
                && let Some((_, token)) = val.trim().split_once(' ')
            {
                vals.push(token.trim().to_owned());
            }
        }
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
        vals.retain(|s| !s.is_empty());
        vals.sort_unstable();
        vals.dedup();
        Self(vals.into())
    }

    fn diagnostic(&self, msg: &str) -> String {
        // Match beyond the display window so a credential crossing its edge is still hidden.
        let end = msg.floor_char_boundary(DIAGNOSTIC_BYTES.min(msg.len()));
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

    pub(super) fn error(&self, mut err: WireError) -> WireError {
        let msg = match &mut err {
            WireError::Auth(msg)
            | WireError::RateLimit { msg, .. }
            | WireError::ContextOverflow(msg)
            | WireError::PreviousResponseNotFound(msg)
            | WireError::InvalidRequest(msg)
            | WireError::TruncatedStream(msg)
            | WireError::Protocol(msg)
            | WireError::Codec(msg)
            | WireError::Transport(msg) => msg,
        };
        *msg = self.diagnostic(msg);
        err
    }
}

pub(super) fn retry_after(h: &HeaderMap, now: SystemTime) -> Option<u64> {
    let s = h.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Some(n.saturating_mul(1000));
    }
    let dt = httpdate::parse_http_date(s)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(dt.as_millis().try_into().unwrap_or(u64::MAX))
}

async fn body(resp: &mut Response) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if chunk.len() > DIAGNOSTIC_BYTES - buf.len() {
            // A partial diagnostic can contain only the prefix of an echoed credential.
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

pub(super) async fn status(mut resp: Response, secrets: &Secrets, wait: Duration) -> WireError {
    let status = resp.status();
    let retry = retry_after(resp.headers(), SystemTime::now());
    if status.is_redirection() {
        return WireError::Transport(format!("provider redirect refused (HTTP {status})"));
    }
    let buf = tokio::time::timeout(wait, body(&mut resp))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&buf);
    let val: Value = serde_json::from_slice(&buf).unwrap_or_default();
    let text = val
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| val["message"].as_str())
        .unwrap_or(&body);
    let err = &val["error"];
    let overflow = [err["code"].as_str(), err["type"].as_str(), Some(text)]
        .into_iter()
        .flatten()
        .any(context_overflow);
    let text = secrets.diagnostic(text);
    let msg = if text.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", text.trim())
    };
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => WireError::Auth(msg),
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE | StatusCode::TOO_MANY_REQUESTS
            if overflow =>
        {
            WireError::ContextOverflow(msg)
        }
        StatusCode::TOO_MANY_REQUESTS => WireError::RateLimit {
            retry_after_ms: retry,
            msg,
        },
        _ if err["code"] == "previous_response_not_found" => {
            WireError::PreviousResponseNotFound(msg)
        }
        StatusCode::BAD_REQUEST => WireError::InvalidRequest(msg),
        _ => WireError::Transport(msg),
    }
}
