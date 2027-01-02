mod client;
mod compact;
mod diagnostic;
mod endpoint;
mod exchange;
mod headers;
mod incoming;
mod quota;
mod retry;
pub use client::{build_client, format_transport_error};
pub use endpoint::Endpoint;
pub use headers::RequestAuth;

pub const CODEX_ORIGINATOR: &str = "ion";
pub use retry::HttpRetryConfig;

use diagnostic::{Secrets, status};
use incoming::Incoming;

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use futures_util::{StreamExt, stream::BoxStream};
use reqwest::{
    Client,
    header::{HeaderMap, HeaderName},
    redirect::Policy,
};
use url::Url;

use crate::{
    Request, StreamEvent, WireError,
    codec::{anthropic, chat, gemini, responses},
};

const SSE_BYTES: usize = 16 * 1024 * 1024;

pub use crate::WireFormat;

#[derive(Debug, Clone, Copy)]
pub struct HttpTimeouts {
    pub connect: Duration,
    pub headers: Duration,
    pub diagnostic: Duration,
    /// Maximum time without protocol progress. SSE comments do not count.
    pub sse_idle: Option<Duration>,
    /// Maximum wait for each non-streaming compaction body chunk.
    pub compact_body: Option<Duration>,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(15),
            headers: Duration::from_secs(60),
            diagnostic: Duration::from_secs(10),
            sse_idle: None,
            compact_body: None,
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
    chat_reasoning: Option<chat::Reasoning>,
    scope_headers: Vec<HeaderName>,
    codex_priority: bool,
    quota: Option<crate::QuotaSource>,
}

impl HttpClient {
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
            chat_reasoning,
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
            resource: endpoint::resource_url(&base_url, wire)?,
            base_url,
            secrets,
            timeouts,
            retry: HttpRetryConfig::default(),
            headers,
            chat_token_field,
            chat_reasoning,
            scope_headers: headers::default_scope_headers(),
            codex_priority: false,
            quota: None,
        })
    }

    pub fn with_codex_priority(mut self) -> Self {
        self.codex_priority = true;
        self
    }

    pub fn with_retry(mut self, retry: HttpRetryConfig) -> Self {
        self.retry = retry;
        self
    }

    pub async fn stream(
        &self,
        req: Arc<Request>,
    ) -> Result<BoxStream<'static, Result<StreamEvent, WireError>>, WireError> {
        self.stream_with_auth(req, &RequestAuth::default()).await
    }

    pub async fn stream_with_auth(
        &self,
        req: Arc<Request>,
        auth: &RequestAuth,
    ) -> Result<BoxStream<'static, Result<StreamEvent, WireError>>, WireError> {
        self.stream_inner(req, auth, true).await
    }

    pub(crate) async fn stream_inner(
        &self,
        req: Arc<Request>,
        auth: &RequestAuth,
        allow_storage: bool,
    ) -> Result<BoxStream<'static, Result<StreamEvent, WireError>>, WireError> {
        let (headers, secrets) = self.transport_headers(&req, auth)?;
        let source = crate::ReplaySource {
            model: req.model.clone(),
            api: Some(self.wire),
            scope: self.scope(None, &headers),
        };
        let projected = match req.for_transport(&source) {
            std::borrow::Cow::Borrowed(_) => req,
            std::borrow::Cow::Owned(filtered) => Arc::new(filtered),
        };
        let req = projected.as_ref();
        let url = self.url(&req.model.model.0)?;
        let body = match self.wire {
            WireFormat::Responses if !allow_storage => responses::encode_stateless(req)?,
            WireFormat::Responses => responses::encode_request(req)?,
            WireFormat::CodexResponses => {
                let mut body = responses::encode_codex_request(req);
                if self.codex_priority {
                    body["service_tier"] = "priority".into();
                }
                body
            }
            WireFormat::Anthropic => anthropic::encode_request(req)?,
            WireFormat::Gemini => gemini::encode_request(req)?,
            WireFormat::ChatCompletions => chat::encode(
                req,
                self.chat_token_field
                    .as_deref()
                    .unwrap_or("max_completion_tokens"),
                self.chat_reasoning
                    .unwrap_or_else(|| chat::Reasoning::for_provider(&req.model.provider.0)),
            )?,
        };
        let client = self.clone();
        let model = req.model.clone();
        exchange::stream(
            projected,
            url,
            body,
            self.retry,
            self.wire,
            move |url, body| {
                let client = client.clone();
                let model = model.clone();
                let headers = headers.clone();
                let secrets = secrets.clone();
                async move { client.send(url, body, &model, headers, secrets).await }
            },
        )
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

    async fn send(
        &self,
        url: Url,
        body: bytes::Bytes,
        model: &crate::ModelRef,
        headers: HeaderMap,
        secrets: Secrets,
    ) -> Result<Incoming, WireError> {
        let resp = self.post(url, body, headers, &secrets).await?;
        Ok(Incoming::new(
            resp,
            self.wire,
            model.provider.clone(),
            &model.model.0,
            secrets,
            self.timeouts.sse_idle,
        ))
    }

    async fn post(
        &self,
        url: Url,
        body: bytes::Bytes,
        headers: HeaderMap,
        secrets: &Secrets,
    ) -> Result<reqwest::Response, WireError> {
        let req = self
            .client
            .post(url)
            .headers(headers)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);

        let resp = tokio::time::timeout(self.timeouts.headers, req.send())
            .await
            .map_err(|_| WireError::RequestTimeout("provider response headers timed out".into()))?
            .map_err(|err| secrets.error(transport(err)))?;
        if let Some(source) = &self.quota
            && (resp.status().is_success() || resp.status().as_u16() == 429)
        {
            source.publish(quota::parse(resp.headers()));
        }
        if !resp.status().is_success() {
            return Err(status(resp, secrets, self.timeouts.diagnostic).await);
        }
        Ok(resp)
    }
}

fn invalid(msg: &str) -> WireError {
    WireError::InvalidRequest(msg.into())
}

fn transport(err: reqwest::Error) -> WireError {
    if err.is_connect() {
        use std::error::Error;
        let mut cause = err.source();
        while let Some(e) = cause {
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused)
            {
                // Only identify the socket target. Request paths, query strings
                // and userinfo may contain credentials.
                let server = err
                    .url()
                    .and_then(|url| {
                        Some(format!(
                            "{}:{}",
                            url.host_str()?,
                            url.port_or_known_default()?
                        ))
                    })
                    .unwrap_or_else(|| "The model server".into());
                return WireError::ConnectionRefused(server);
            }
            cause = e.source();
        }
    } else if err.is_timeout() {
        return WireError::RequestTimeout(format_transport_error(err));
    }
    WireError::Transport(format_transport_error(err))
}

#[cfg(test)]
mod tests;
