use std::{
    collections::VecDeque,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::SystemTime,
};

use bytes::Bytes;
use futures_core::Stream;
use futures_util::stream;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER},
    redirect::Policy,
};
use url::{Host, Url};

use crate::{
    ProviderId, Request, Response, SseDecoder, SseEvent, StreamEvent, WireError,
    codec::{anthropic, chat, gemini, responses},
};

const DIAGNOSTIC_BYTES: usize = 4096;
const SSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    Responses,
    Anthropic,
    Gemini,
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
        let headers = endpoint.headers()?;
        let Endpoint {
            wire,
            base_url,
            api_key,
            chat_token_field,
            ..
        } = endpoint;
        validate_url(&base_url)?;
        if wire == WireFormat::ChatCompletions
            && let Some(field) = &chat_token_field
        {
            chat::validate_token_field(field)?;
        }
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
        let resp = self
            .client
            .post(url)
            .headers(self.headers.clone())
            .json(&body)
            .send()
            .await
            .map_err(transport)?;
        if !resp.status().is_success() {
            return Err(status(resp, self.api_key.as_deref()).await);
        }
        let rx = Incoming::new(resp, self.wire, req.model.provider.clone());
        Ok(stream::unfold(rx, |mut rx| async move {
            match rx.next().await {
                Ok(Some(ev)) => Some((Ok(ev), rx)),
                Ok(None) => None,
                Err(err) => {
                    rx.codec = None;
                    rx.frames.clear();
                    rx.out.clear();
                    Some((Err(err), rx))
                }
            }
        }))
    }

    fn url(&self, model: &str) -> Result<Url, WireError> {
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
            let model = model.strip_prefix("models/").unwrap_or(model);
            if model.is_empty() || model.contains('/') {
                return Err(invalid("invalid Gemini model ID"));
            }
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

struct Incoming {
    body: reqwest::Response,
    chunk: Bytes,
    sse: SseDecoder,
    codec: Option<Decoder>,
    frames: VecDeque<SseEvent>,
    out: VecDeque<StreamEvent>,
}

impl Incoming {
    fn new(body: reqwest::Response, wire: WireFormat, provider: ProviderId) -> Self {
        Self {
            body,
            chunk: Bytes::new(),
            sse: SseDecoder::new(),
            codec: Some(Decoder::new(wire, provider)),
            frames: VecDeque::new(),
            out: VecDeque::new(),
        }
    }

    async fn next(&mut self) -> Result<Option<StreamEvent>, WireError> {
        loop {
            if let Some(ev) = self.out.pop_front() {
                return Ok(Some(ev));
            }
            let Some(codec) = &mut self.codec else {
                return Ok(None);
            };
            if let Some(ev) = self.frames.pop_front() {
                if ev.data.len() + ev.event.as_ref().map_or(0, String::len) > SSE_BYTES {
                    return Err(frame_limit());
                }
                let out = codec.feed(&ev)?;
                if matches!(out.last(), Some(StreamEvent::Done(_))) {
                    self.codec = None;
                    self.frames.clear();
                }
                self.out.extend(out);
                continue;
            }
            if self.sse.buffered() > SSE_BYTES {
                return Err(frame_limit());
            }
            if self.chunk.is_empty() {
                match self.body.chunk().await.map_err(transport)? {
                    Some(chunk) => self.chunk = chunk,
                    None => {
                        if let Some(ev) = self.sse.finish() {
                            self.frames.push_back(ev);
                            continue;
                        }
                        return self
                            .codec
                            .take()
                            .map(|codec| codec.finish().map(StreamEvent::Done))
                            .transpose();
                    }
                }
            }
            let buf = self.chunk.split_to(self.chunk.len().min(8192));
            self.frames.extend(self.sse.feed(&buf));
        }
    }
}

enum Decoder {
    Responses(responses::ResponsesDecoder),
    Anthropic(anthropic::AnthropicDecoder),
    Gemini(gemini::GeminiDecoder),
    Chat(chat::ChatDecoder),
}

impl Decoder {
    fn new(wire: WireFormat, provider: ProviderId) -> Self {
        match wire {
            WireFormat::Responses => Self::Responses(responses::ResponsesDecoder::new(provider)),
            WireFormat::Anthropic => Self::Anthropic(anthropic::AnthropicDecoder::new(provider)),
            WireFormat::Gemini => Self::Gemini(gemini::GeminiDecoder::new(provider)),
            WireFormat::ChatCompletions => Self::Chat(chat::ChatDecoder::new()),
        }
    }

    fn feed(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
        match self {
            Self::Responses(d) => d.feed(ev),
            Self::Anthropic(d) => d.feed(ev),
            Self::Gemini(d) => d.feed(ev),
            Self::Chat(d) => d.feed(ev),
        }
    }

    fn finish(self) -> Result<Response, WireError> {
        match self {
            Self::Responses(d) => d.finish(),
            Self::Anthropic(d) => d.finish(),
            Self::Gemini(d) => d.finish(),
            Self::Chat(d) => d.finish(),
        }
    }
}

fn invalid(msg: &str) -> WireError {
    WireError::InvalidRequest(msg.into())
}

fn frame_limit() -> WireError {
    WireError::Protocol("provider SSE event exceeds 16 MiB".into())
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
    let overflow = matches!(code, "context_length_exceeded" | "context_window_exceeded")
        || context_overflow(text);
    let text = match key.filter(|k| !k.is_empty()) {
        Some(key) => text.replace(key, "[redacted]"),
        None => text.into(),
    };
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
        StatusCode::BAD_REQUEST if overflow => WireError::ContextOverflow(msg),
        StatusCode::BAD_REQUEST => WireError::InvalidRequest(msg),
        _ => WireError::Transport(msg),
    }
}

fn context_overflow(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    s.contains("maximum context length")
        || s.contains("context length exceeded")
        || s.contains("prompt is too long")
        || s.contains("input is too long")
        || s.contains("input token count exceeds")
        || (s.contains("context window")
            && ["exceed", "too long", "limit", "maximum"]
                .iter()
                .any(|p| s.contains(p)))
}

#[cfg(test)]
mod tests;
