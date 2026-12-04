mod exchange;
mod incoming;

use incoming::Incoming;

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::SystemTime,
};

use futures_core::Stream;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::{
    ProviderId, Request, StreamEvent, WireError,
    codec::{anthropic, chat, context_overflow, gemini, responses},
};

const DIAGNOSTIC_BYTES: usize = 4096;
const SSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    Responses,
    Anthropic,
    Gemini,
    #[serde(rename = "chat")]
    ChatCompletions,
}

#[derive(Clone)]
pub struct Endpoint {
    pub wire: WireFormat,
    pub base_url: Url,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub chat_token_field: Option<String>,
}

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    wire: WireFormat,
    base_url: Url,
    api_key: Option<String>,
    headers: HeaderMap,
    chat_token_field: Option<String>,
}

impl HttpClient {
    pub fn new(endpoint: Endpoint) -> Result<Self, WireError> {
        endpoint.validate_settings()?;
        let headers = endpoint.headers()?;
        let Endpoint {
            wire,
            base_url,
            api_key,
            chat_token_field,
            ..
        } = endpoint;
        let mut client = Client::builder().redirect(Policy::none());
        if base_url.scheme() == "http" {
            // Even environment proxies and a local DNS override must not receive loopback credentials.
            client = client.no_proxy().resolve_to_addrs(
                "localhost",
                &[
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                ],
            );
        }
        Ok(Self {
            client: client.build().map_err(transport)?,
            wire,
            base_url,
            api_key,
            headers,
            chat_token_field,
        })
    }

    pub async fn stream(
        &self,
        req: &Request,
    ) -> Result<impl Stream<Item = Result<StreamEvent, WireError>> + use<>, WireError> {
        let url = self.url(&req.model.model.0)?;
        let body = match self.wire {
            WireFormat::Responses => responses::encode_request(req)?,
            WireFormat::Anthropic => anthropic::encode_request(req)?,
            WireFormat::Gemini => gemini::encode_request(req)?,
            WireFormat::ChatCompletions => chat::encode_request(
                req,
                self.chat_token_field
                    .as_deref()
                    .unwrap_or("max_completion_tokens"),
            )?,
        };
        let client = self.clone();
        let provider = req.model.provider.clone();
        exchange::stream(req, url, body, move |url, body| {
            let client = client.clone();
            let provider = provider.clone();
            async move { client.send(url, &body, &provider).await }
        })
        .await
    }

    async fn send(
        &self,
        url: Url,
        body: &serde_json::Value,
        provider: &ProviderId,
    ) -> Result<Incoming, WireError> {
        let resp = self
            .client
            .post(url)
            .headers(self.headers.clone())
            .json(body)
            .send()
            .await
            .map_err(|err| redact_error(transport(err), self.api_key.as_deref()))?;
        if !resp.status().is_success() {
            return Err(status(resp, self.api_key.as_deref()).await);
        }
        Ok(Incoming::new(
            resp,
            self.wire,
            provider.clone(),
            self.api_key.clone(),
        ))
    }

    fn url(&self, model: &str) -> Result<Url, WireError> {
        let model = validate_model(self.wire, model)?;
        let mut url = self.base_url.clone();
        let resource = match self.wire {
            WireFormat::Responses => "responses",
            WireFormat::Anthropic => "messages",
            WireFormat::Gemini => "models",
            WireFormat::ChatCompletions => "chat/completions",
        };
        let root = url.path() == "/";
        let mut path = url
            .path_segments_mut()
            .map_err(|_| invalid("provider URL is not a base URL"))?;
        path.pop_if_empty();
        if root {
            path.push(if self.wire == WireFormat::Gemini {
                "v1beta"
            } else {
                "v1"
            });
        }
        path.extend(resource.split('/'));
        if self.wire == WireFormat::Gemini {
            path.push(&format!("{model}:streamGenerateContent"));
        }
        drop(path);
        if self.wire == WireFormat::Gemini {
            let query: Vec<_> = url
                .query_pairs()
                .filter(|(k, _)| k != "alt")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(query)
                .append_pair("alt", "sse");
        }
        url.set_fragment(None);
        Ok(url)
    }
}

fn validate_url(url: &Url) -> Result<(), WireError> {
    let loopback = matches!(url.host(), Some(Host::Domain("localhost")))
        || matches!(url.host(), Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST)
        || matches!(url.host(), Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST);
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            "provider URL must use HTTPS or direct loopback HTTP without userinfo",
        ));
    }
    Ok(())
}

impl Endpoint {
    pub fn validate(&self) -> Result<(), WireError> {
        self.validate_settings()?;
        self.headers().map(|_| ())
    }

    pub fn validate_model(&self, model: &str) -> Result<(), WireError> {
        validate_model(self.wire, model).map(|_| ())
    }

    fn validate_settings(&self) -> Result<(), WireError> {
        validate_url(&self.base_url)?;
        if self.wire == WireFormat::ChatCompletions
            && let Some(field) = &self.chat_token_field
        {
            chat::validate_token_field(field)?;
        }
        Ok(())
    }

    fn headers(&self) -> Result<HeaderMap, WireError> {
        let mut out = HeaderMap::new();
        out.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        if self.wire == WireFormat::Anthropic {
            out.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        for (name, val) in &self.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid("invalid header name"))?;
            if matches!(
                name.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "accept"
                    | "authorization"
                    | "x-api-key"
                    | "x-goog-api-key"
                    | "anthropic-version"
            ) || out.contains_key(&name)
            {
                return Err(invalid("reserved or repeated custom header"));
            }
            let mut val =
                HeaderValue::from_str(val).map_err(|_| invalid("invalid header value"))?;
            val.set_sensitive(true);
            out.insert(name, val);
        }
        if let Some(key) = &self.api_key {
            let (name, val) = match self.wire {
                WireFormat::Anthropic => (HeaderName::from_static("x-api-key"), key.clone()),
                WireFormat::Gemini => (HeaderName::from_static("x-goog-api-key"), key.clone()),
                _ => (AUTHORIZATION, format!("Bearer {key}")),
            };
            let mut val =
                HeaderValue::from_str(&val).map_err(|_| invalid("invalid API key header"))?;
            val.set_sensitive(true);
            out.insert(name, val);
        }
        Ok(out)
    }
}

fn invalid(msg: &str) -> WireError {
    WireError::InvalidRequest(msg.into())
}

fn validate_model(wire: WireFormat, model: &str) -> Result<&str, WireError> {
    if model.trim().is_empty() || model.chars().any(char::is_control) {
        return Err(invalid("invalid model ID"));
    }
    if wire == WireFormat::Gemini {
        let model = model.strip_prefix("models/").unwrap_or(model);
        if model.is_empty()
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid("invalid Gemini model ID"));
        }
        return Ok(model);
    }
    Ok(model)
}

fn transport(err: reqwest::Error) -> WireError {
    WireError::Transport(err.without_url().to_string())
}

fn retry_after(h: &HeaderMap, now: SystemTime) -> Option<u64> {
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

async fn status(mut resp: reqwest::Response, key: Option<&str>) -> WireError {
    let status = resp.status();
    let retry = retry_after(resp.headers(), SystemTime::now());
    if status.is_redirection() {
        return WireError::Transport(format!("provider redirect refused (HTTP {status})"));
    }
    let mut buf = Vec::new();
    while buf.len() < DIAGNOSTIC_BYTES {
        let Ok(Some(chunk)) = resp.chunk().await else {
            break;
        };
        let n = chunk.len().min(DIAGNOSTIC_BYTES - buf.len());
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf);
    let val: serde_json::Value = serde_json::from_slice(&buf).unwrap_or_default();
    let text = val
        .pointer("/error/message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| val["message"].as_str())
        .unwrap_or(&body);
    let code = val
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let overflow = context_overflow(code) || context_overflow(text);
    let text = redact_key(text, key);
    let text: String = text.chars().filter(|c| !c.is_control()).take(512).collect();
    let msg = if text.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", text.trim())
    };
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => WireError::Auth(msg),
        StatusCode::TOO_MANY_REQUESTS => WireError::RateLimit {
            retry_after_ms: retry,
            msg,
        },
        StatusCode::PAYLOAD_TOO_LARGE => WireError::ContextOverflow(msg),
        _ if code == "previous_response_not_found" => WireError::PreviousResponseNotFound(msg),
        StatusCode::BAD_REQUEST if overflow => WireError::ContextOverflow(msg),
        StatusCode::BAD_REQUEST => WireError::InvalidRequest(msg),
        _ => WireError::Transport(msg),
    }
}

fn redact_error(mut err: WireError, key: Option<&str>) -> WireError {
    let msg = match &mut err {
        WireError::Auth(msg)
        | WireError::RateLimit { msg, .. }
        | WireError::ContextOverflow(msg)
        | WireError::PreviousResponseNotFound(msg)
        | WireError::InvalidRequest(msg)
        | WireError::TruncatedStream(msg)
        | WireError::Protocol(msg)
        | WireError::Transport(msg) => msg,
    };
    if let std::borrow::Cow::Owned(redacted) = redact_key(msg, key) {
        *msg = redacted;
    }
    err
}

fn redact_key<'a>(msg: &'a str, key: Option<&str>) -> std::borrow::Cow<'a, str> {
    match key.filter(|key| !key.is_empty() && msg.contains(key)) {
        Some(key) => msg.replace(key, "[redacted]").into(),
        None => msg.into(),
    }
}

#[cfg(test)]
mod tests;
