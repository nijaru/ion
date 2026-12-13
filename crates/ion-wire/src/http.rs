mod client;
mod diagnostic;
mod exchange;
mod incoming;
mod retry;
pub use client::{build_client, format_transport_error};
pub use retry::HttpRetryConfig;

use diagnostic::{Secrets, status};
use incoming::Incoming;

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use futures_core::Stream;
use futures_util::{StreamExt, stream::BoxStream};
use reqwest::{
    Client,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
    redirect::Policy,
};
use url::{Host, Url};

use crate::{
    Request, StreamEvent, WireError,
    codec::{anthropic, chat, gemini, responses},
};

const SSE_BYTES: usize = 16 * 1024 * 1024;

pub use crate::WireFormat;

#[derive(Clone)]
pub struct Endpoint {
    pub wire: WireFormat,
    pub base_url: Url,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub chat_token_field: Option<String>,
}

#[derive(Clone, Default)]
pub struct RequestAuth {
    pub bearer: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for RequestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestAuth").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HttpTimeouts {
    pub connect: Duration,
    pub headers: Duration,
    pub diagnostic: Duration,
    pub sse_idle: Duration,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(15),
            headers: Duration::from_secs(60),
            diagnostic: Duration::from_secs(10),
            sse_idle: Duration::from_secs(120),
        }
    }
}

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    wire: WireFormat,
    base_url: Url,
    resource: Url,
    secrets: Secrets,
    timeouts: HttpTimeouts,
    retry: HttpRetryConfig,
    headers: HeaderMap,
    chat_token_field: Option<String>,
    scope_headers: Vec<HeaderName>,
}

impl HttpClient {
    pub fn supports_inline_settings(&self, model: &str) -> bool {
        if self.wire == WireFormat::Anthropic {
            return self.supports_tool_mask(model);
        }
        self.wire == WireFormat::Responses
            && self.resource.as_str() == "https://api.openai.com/v1/responses"
            && matches!(
                model,
                "gpt-6-astra"
                    | "gpt-6-sol"
                    | "gpt-6-luna"
                    | "gpt-6.1-sol"
                    | "gpt-6.1-terra"
                    | "gpt-6.2-astra"
                    | "gpt-6.2-sol"
                    | "gpt-6.3-astra"
            )
    }

    pub fn supports_tool_mask(&self, model: &str) -> bool {
        match (self.wire, self.resource.as_str()) {
            (WireFormat::Responses, "https://api.openai.com/v1/responses") => true,
            (WireFormat::Gemini, "https://generativelanguage.googleapis.com/v1beta/models") => {
                matches!(
                    model,
                    "gemini-3.1-pro-preview"
                        | "gemini-3-flash-preview"
                        | "gemini-4-hydrogen"
                        | "gemini-4-neon"
                        | "gemini-4-carbon"
                )
            }
            (WireFormat::Anthropic, "https://api.anthropic.com/v1/messages") => {
                anthropic::supports_inline_tools(model)
            }
            _ => false,
        }
    }

    pub fn route(&self) -> (&Url, WireFormat, Option<&str>) {
        (&self.base_url, self.wire, self.chat_token_field.as_deref())
    }

    pub fn new(endpoint: Endpoint) -> Result<Self, WireError> {
        Self::with_timeouts(endpoint, HttpTimeouts::default())
    }

    pub fn with_timeouts(endpoint: Endpoint, timeouts: HttpTimeouts) -> Result<Self, WireError> {
        endpoint.validate_settings()?;
        let headers = endpoint.headers()?;
        let secrets = Secrets::new(&endpoint);
        let Endpoint {
            wire,
            base_url,
            chat_token_field,
            ..
        } = endpoint;
        let client = build_client(|mut b| {
            b = b.redirect(Policy::none()).connect_timeout(timeouts.connect);
            if base_url.scheme() == "http" {
                b = b.no_proxy();
                if base_url.host_str() == Some("localhost") {
                    b = b.resolve_to_addrs(
                        "localhost",
                        &[
                            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                            SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                        ],
                    );
                }
            }
            b
        })
        .map_err(|err| secrets.error(transport(err)))?;
        Ok(Self {
            client,
            wire,
            resource: resource_url(&base_url, wire)?,
            base_url,
            secrets,
            timeouts,
            retry: HttpRetryConfig::default(),
            headers,
            chat_token_field,
            // Codex's account id has always partitioned replay; keep it
            // declared by default so undeclared configs behave exactly as before.
            scope_headers: vec![HeaderName::from_static("chatgpt-account-id")],
        })
    }

    /// Bind native history to the resolved HTTP resource plus every declared
    /// identity input: the caller's account (when given) and the values of the
    /// scope-bearing headers. A query may contain both secrets and routing
    /// selectors: don't persist it or guess which values can be ignored.
    pub fn replay_scope(&self, account: Option<&str>) -> Option<crate::ReplayScope> {
        self.scope(account, &self.headers)
    }

    /// Declare additional header names whose values identify the transport
    /// partition and must fold into the replay scope. Credential headers are
    /// rejected at the boundary: scope never hashes bearer tokens.
    pub fn with_scope_headers<I, S>(mut self, names: I) -> Result<Self, WireError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for name in names {
            let name = HeaderName::from_bytes(name.as_ref().as_bytes())
                .map_err(|_| invalid("invalid scope header name"))?;
            if reserved(&name) || credential(&name) {
                return Err(invalid("scope header must not be reserved or a credential"));
            }
            if !self.scope_headers.contains(&name) {
                self.scope_headers.push(name);
            }
        }
        Ok(self)
    }

    /// Identify explicitly configured routing headers for execution authority,
    /// independently of whether the endpoint permits native replay.
    pub fn routing_identity(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};

        if self.scope_headers.len() == 1 && !self.headers.contains_key(&self.scope_headers[0]) {
            return None;
        }
        let mut names: Vec<_> = self.scope_headers.iter().collect();
        names.sort_unstable_by_key(|name| name.as_str());
        let mut hash = Sha256::new();
        hash.update(b"ion routing headers v1\0");
        for name in names {
            hash.update((name.as_str().len() as u64).to_be_bytes());
            hash.update(name.as_str());
            let values = self.headers.get_all(name);
            hash.update((values.iter().count() as u64).to_be_bytes());
            for value in values.iter() {
                hash.update((value.as_bytes().len() as u64).to_be_bytes());
                hash.update(value.as_bytes());
            }
        }
        Some(hash.finalize().into())
    }

    fn scope(&self, account: Option<&str>, headers: &HeaderMap) -> Option<crate::ReplayScope> {
        if self.base_url.query().is_some() {
            return None;
        }
        let mut declared = Vec::with_capacity(self.scope_headers.len());
        for name in &self.scope_headers {
            let values = headers
                .get_all(name)
                .iter()
                .map(|value| value.to_str().ok())
                .collect::<Option<Vec<_>>>()?;
            declared.push((name.as_str(), values));
        }
        declared.sort_unstable_by_key(|(name, _)| *name);
        // Preserve the original account-only partition, but don't collapse
        // independent declared routing dimensions into an unnamed value set.
        if let [("chatgpt-account-id", values)] = declared.as_slice() {
            match values.as_slice() {
                [] => return Some(crate::ReplayScope::new(self.resource.as_str(), account)),
                [v] if account.is_none_or(|a| a == *v) => {
                    return Some(crate::ReplayScope::new(self.resource.as_str(), Some(v)));
                }
                _ => {}
            }
        }
        crate::ReplayScope::partitioned(self.resource.as_str(), account, &declared)
    }

    pub fn with_retry(mut self, retry: HttpRetryConfig) -> Self {
        self.retry = retry;
        self
    }

    pub async fn stream(
        &self,
        req: &Request,
    ) -> Result<impl Stream<Item = Result<StreamEvent, WireError>> + use<>, WireError> {
        self.stream_with_auth(req, &RequestAuth::default()).await
    }

    pub async fn stream_with_auth(
        &self,
        req: &Request,
        auth: &RequestAuth,
    ) -> Result<BoxStream<'static, Result<StreamEvent, WireError>>, WireError> {
        let (headers, secrets) = self.transport_headers(req, auth)?;
        let source = crate::ReplaySource {
            model: req.model.clone(),
            api: Some(self.wire),
            scope: self.scope(None, &headers),
        };
        let projected = req.for_transport(&source);
        let req = projected.as_ref();
        let url = self.url(&req.model.model.0)?;
        let body = match self.wire {
            WireFormat::Responses => responses::encode_request(req)?,
            WireFormat::CodexResponses => responses::encode_codex_request(req),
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
        let model = req.model.clone();
        exchange::stream(req, url, body, self.retry, self.wire, move |url, body| {
            let client = client.clone();
            let model = model.clone();
            let headers = headers.clone();
            let secrets = secrets.clone();
            async move { client.send(url, body, &model, headers, secrets).await }
        })
        .await
        .map(|stream| {
            stream
                .map(move |mut event| {
                    if let Ok(StreamEvent::Done(response)) = &mut event {
                        response.bind_replay(&source);
                    }
                    event
                })
                .boxed()
        })
    }

    fn transport_headers(
        &self,
        req: &Request,
        auth: &RequestAuth,
    ) -> Result<(HeaderMap, Secrets), WireError> {
        if req.settings_history.is_some() && !self.supports_inline_settings(&req.model.model.0) {
            return Err(invalid("this route cannot apply inline settings"));
        }
        let masked =
            !req.inactive_tools.is_empty() || req.tool_history.is_some() || req.validated_tools;
        if masked && !self.supports_tool_mask(&req.model.model.0)
            || req.tool_history.is_some()
                && !(self.wire == WireFormat::Anthropic
                    || self.wire == WireFormat::Responses && req.settings_history.is_some())
            || req.validated_tools && self.wire != WireFormat::Gemini
        {
            return Err(invalid("this route cannot mask tool declarations"));
        }
        let (mut headers, secrets) = self.request_headers(auth)?;
        if self.wire == WireFormat::Anthropic {
            let mut betas = Vec::new();
            for val in headers.get_all("anthropic-beta") {
                if let Ok(s) = val.to_str() {
                    for item in s.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        if !betas.iter().any(|b: &String| b == item) {
                            betas.push(item.to_owned());
                        }
                    }
                }
            }
            for (enabled, beta) in [
                (masked, "inline-tools-2026-09-15"),
                (
                    anthropic::inline_effort(req),
                    "mid-conversation-output-config-2026-07-01",
                ),
            ] {
                if enabled && !betas.iter().any(|b| b == beta) {
                    betas.push(beta.to_owned());
                }
            }
            if !betas.is_empty() {
                headers.insert(
                    "anthropic-beta",
                    HeaderValue::from_str(&betas.join(","))
                        .map_err(|_| invalid("invalid anthropic-beta header"))?,
                );
            }
        }
        if self.wire == WireFormat::CodexResponses
            && let Some(id) = &req.session_id
        {
            let id = HeaderValue::from_str(id).map_err(|_| invalid("invalid session ID header"))?;
            headers.insert("session-id", id.clone());
            headers.insert("x-client-request-id", id);
        }

        Ok((headers, secrets))
    }

    fn request_headers(&self, auth: &RequestAuth) -> Result<(HeaderMap, Secrets), WireError> {
        let mut headers = self.headers.clone();
        if auth.bearer.is_none() && auth.headers.is_empty() {
            return Ok((headers, self.secrets.clone()));
        }
        validate_url(&self.base_url, true)?;
        let mut extra = custom_headers(&auth.headers)?;
        if let Some(token) = &auth.bearer {
            let val = sensitive(&format!("Bearer {token}"))?;
            if extra.insert(AUTHORIZATION, val).is_some() {
                return Err(invalid("custom header duplicates the bearer header"));
            }
        }
        headers.extend(extra);
        Ok((headers, self.secrets.with_auth(auth)))
    }

    async fn send(
        &self,
        url: Url,
        body: bytes::Bytes,
        model: &crate::ModelRef,
        headers: HeaderMap,
        secrets: Secrets,
    ) -> Result<Incoming, WireError> {
        let req = self
            .client
            .post(url)
            .headers(headers)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);

        let resp = tokio::time::timeout(self.timeouts.headers, req.send())
            .await
            .map_err(|_| WireError::Transport("provider response headers timed out".into()))?
            .map_err(|err| secrets.error(transport(err)))?;
        if !resp.status().is_success() {
            return Err(status(resp, &secrets, self.timeouts.diagnostic).await);
        }
        Ok(Incoming::new(
            resp,
            self.wire,
            model.provider.clone(),
            &model.model.0,
            secrets,
            self.timeouts.sse_idle,
        ))
    }

    fn url(&self, model: &str) -> Result<Url, WireError> {
        let model = validate_model(self.wire, model)?;
        let mut url = self.resource.clone();
        if self.wire == WireFormat::Gemini {
            url.path_segments_mut()
                .map_err(|_| invalid("provider URL is not a base URL"))?
                .push(&format!("{model}:streamGenerateContent"));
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
        Ok(url)
    }
}

fn resource_url(base: &Url, wire: WireFormat) -> Result<Url, WireError> {
    let mut url = base.clone();
    url.set_fragment(None);
    let resource = match wire {
        WireFormat::Responses | WireFormat::CodexResponses => "responses",
        WireFormat::Anthropic => "messages",
        WireFormat::Gemini => "models",
        WireFormat::ChatCompletions => "chat/completions",
    };
    let root = url.path() == "/";
    let mut path = url
        .path_segments_mut()
        .map_err(|_| invalid("provider URL is not a base URL"))?;
    path.pop_if_empty();
    if root && wire != WireFormat::CodexResponses {
        path.push(if wire == WireFormat::Gemini {
            "v1beta"
        } else {
            "v1"
        });
    }
    path.extend(resource.split('/'));
    drop(path);
    Ok(url)
}

fn validate_url(url: &Url, authenticated: bool) -> Result<(), WireError> {
    let loopback = matches!(url.host(), Some(Host::Domain("localhost")))
        || matches!(url.host(), Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST)
        || matches!(url.host(), Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST);
    if !(url.scheme() == "https" || (url.scheme() == "http" && (!authenticated || loopback)))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            "provider URL must use HTTP(S) without userinfo and HTTPS or direct loopback for authentication",
        ));
    }
    Ok(())
}

impl Endpoint {
    pub fn validate_authenticated_url(&self) -> Result<(), WireError> {
        validate_url(&self.base_url, true)
    }

    pub fn validate(&self) -> Result<(), WireError> {
        self.validate_settings()?;
        self.headers().map(|_| ())
    }

    pub fn validate_model(&self, model: &str) -> Result<(), WireError> {
        validate_model(self.wire, model).map(|_| ())
    }

    fn validate_settings(&self) -> Result<(), WireError> {
        let authenticated = self.wire == WireFormat::CodexResponses
            || self.api_key.is_some()
            || self.headers.iter().any(|(name, _)| {
                ["authorization", "x-api-key", "x-goog-api-key"]
                    .iter()
                    .any(|header| name.eq_ignore_ascii_case(header))
            });
        validate_url(&self.base_url, authenticated)?;
        if self.wire == WireFormat::ChatCompletions
            && let Some(field) = &self.chat_token_field
        {
            chat::validate_token_field(field)?;
        }
        Ok(())
    }

    fn headers(&self) -> Result<HeaderMap, WireError> {
        let mut out = custom_headers(&self.headers)?;
        out.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        match self.wire {
            WireFormat::Anthropic => {
                out.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
            WireFormat::CodexResponses => {
                // Static Codex wire headers stay outside Secrets so short values like "ion"
                // never mangle diagnostic text such as "session" or "connection".
                out.entry("openai-beta")
                    .or_insert(HeaderValue::from_static("responses=experimental"));
                out.entry("originator")
                    .or_insert(HeaderValue::from_static("ion"));
                out.entry(USER_AGENT)
                    .or_insert(HeaderValue::from_static(concat!(
                        "ion/",
                        env!("CARGO_PKG_VERSION")
                    )));
            }
            _ => {}
        }
        if let Some(key) = &self.api_key {
            let (name, val) = match self.wire {
                WireFormat::Anthropic => (HeaderName::from_static("x-api-key"), key.clone()),
                WireFormat::Gemini => (HeaderName::from_static("x-goog-api-key"), key.clone()),
                _ => (AUTHORIZATION, format!("Bearer {key}")),
            };
            let val = sensitive(&val).map_err(|_| invalid("invalid API key header"))?;
            if out.insert(name, val).is_some() {
                return Err(invalid("custom header duplicates the API key header"));
            }
        }
        Ok(out)
    }
}

fn custom_headers(headers: &[(String, String)]) -> Result<HeaderMap, WireError> {
    let mut out = HeaderMap::new();
    for (name, val) in headers {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("invalid header name"))?;
        if reserved(&name) || out.contains_key(&name) {
            return Err(invalid("reserved or repeated custom header"));
        }
        out.insert(name, sensitive(val)?);
    }
    Ok(out)
}

fn reserved(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "accept"
            | "anthropic-version"
    )
}

fn credential(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "x-api-key" | "x-goog-api-key"
    )
}

fn sensitive(val: &str) -> Result<HeaderValue, WireError> {
    let mut val = HeaderValue::from_str(val).map_err(|_| invalid("invalid header value"))?;
    val.set_sensitive(true);
    Ok(val)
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
    WireError::Transport(format_transport_error(err))
}

#[cfg(test)]
mod tests;
