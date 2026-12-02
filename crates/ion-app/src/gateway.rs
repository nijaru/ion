//! Operator-owned request options for an explicitly configured custom route.
use anyhow::{Context, Result, ensure};
use reqwest::{
    Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};

use crate::{HttpWire, Selection, workspace_identity::WorkspaceIdentity};

pub use reqwest::{Request as GatewayRequest, Response as GatewayResponse};

/// Trusted embedder hook at the prepared HTTP request boundary. The request
/// can contain credentials. Execute it once, unchanged, with no redirects or
/// background retries. Dropping the future or response must release local I/O
/// custody; do not spawn detached work. A remote effect is not thereby undone.
pub trait GatewayTransport: Send + Sync {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> ion_ai::BoxFuture<'_, Result<GatewayResponse, GatewaySendError>>;
}

/// Send failed without an observed HTTP response. May have reached the server.
/// No embedder-provided diagnostic or credential material enters Session state.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("custom gateway transport did not return an HTTP response")]
pub struct GatewaySendError;

pub(crate) struct ScopedGatewayTransport {
    pub(crate) selected: Selection,
    pub(crate) workspace: WorkspaceIdentity,
    pub(crate) transport: std::sync::Arc<dyn GatewayTransport>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatTokenField {
    MaxTokens,
    MaxCompletionTokens,
}

impl ChatTokenField {
    pub const VALUES: &[(&str, Self)] = &[
        ("max_tokens", Self::MaxTokens),
        ("max_completion_tokens", Self::MaxCompletionTokens),
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

impl std::str::FromStr for ChatTokenField {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::VALUES
            .iter()
            .find_map(|(name, field)| (*name == value).then_some(*field))
            .ok_or("expected max_tokens or max_completion_tokens")
    }
}

/// Only the environment variable name is saved, never its value.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayHeader {
    pub name: String,
    pub env: String,
}

impl std::str::FromStr for GatewayHeader {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, env) = value.split_once('=').ok_or("expected HEADER=ENV_VAR")?;
        if !valid_env_name(env) {
            return Err("expected HEADER=ENV_VAR, not a literal header value");
        }
        Ok(Self {
            name: name.into(),
            env: env.into(),
        })
    }
}

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayOptions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<GatewayHeader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_token_field: Option<ChatTokenField>,
}

impl GatewayOptions {
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty() && self.chat_token_field.is_none()
    }

    pub(crate) fn bind(&self, endpoint: &str, wire: HttpWire) -> Result<BoundGateway> {
        ensure!(
            self.chat_token_field.is_none()
                || matches!(
                    wire,
                    HttpWire::ChatCompletions
                        | HttpWire::OpenRouterChat
                        | HttpWire::LlamaCppNoThinking
                ),
            "--chat-token-field requires a custom Chat Completions wire"
        );
        ensure!(
            self.headers.len() <= 16,
            "at most 16 gateway headers are allowed"
        );
        if !self.headers.is_empty() {
            let url = Url::parse(endpoint).context("invalid gateway endpoint")?;
            let loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                Some(url::Host::Domain(domain)) => domain == "localhost",
                None => false,
            };
            ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && loopback),
                "gateway headers require HTTPS or a loopback HTTP endpoint"
            );
        }
        let mut headers = Vec::<(HeaderName, String)>::with_capacity(self.headers.len());
        for header in &self.headers {
            ensure!(header.name.len() <= 128, "gateway header name is too long");
            let name = HeaderName::from_bytes(header.name.as_bytes())
                .context("invalid gateway header name")?;
            ensure!(
                !reserved(name.as_str()),
                "gateway header {name} is reserved"
            );
            ensure!(
                !headers.iter().any(|(bound, _)| *bound == name),
                "duplicate gateway header {name}"
            );
            ensure!(
                valid_env_name(&header.env),
                "gateway header {name} requires an environment variable name"
            );
            headers.push((name, header.env.clone()));
        }
        Ok(BoundGateway {
            headers,
            chat_token_field: self.chat_token_field,
        })
    }
}

#[derive(Default)]
pub(crate) struct BoundGateway {
    headers: Vec<(HeaderName, String)>,
    pub(crate) chat_token_field: Option<ChatTokenField>,
}

impl BoundGateway {
    pub(crate) fn has_headers(&self) -> bool {
        !self.headers.is_empty()
    }

    pub(crate) fn resolve_headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::with_capacity(self.headers.len());
        for (name, env) in &self.headers {
            let value = std::env::var(env)
                .ok()
                .filter(|s| !s.is_empty() && s.len() <= 8192)
                .with_context(|| {
                    format!(
                        "gateway header {name}: set {env} to a nonempty value of at most 8192 bytes"
                    )
                })?;
            let mut value = HeaderValue::from_str(&value)
                .with_context(|| format!("gateway header {name}: invalid HTTP value in {env}"))?;
            value.set_sensitive(true);
            headers.insert(name.clone(), value);
        }
        Ok(headers)
    }
}

fn valid_env_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 128
        && bytes
            .next()
            .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn reserved(name: &str) -> bool {
    // The transport owns authentication, framing, origin routing, and stream negotiation.
    name.starts_with("proxy-")
        || name.starts_with("x-forwarded-")
        || name.starts_with("content-")
        || matches!(
            name,
            "accept"
                | "accept-encoding"
                | "anthropic-beta"
                | "anthropic-version"
                | "authorization"
                | "connection"
                | "cookie"
                | "expect"
                | "forwarded"
                | "host"
                | "keep-alive"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "x-api-key"
                | "x-goog-api-key"
        )
}
