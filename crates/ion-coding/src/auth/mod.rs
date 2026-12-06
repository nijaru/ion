mod callback;
mod device;
mod oauth;
mod provider;
mod store;

use std::{
    env, io,
    time::{SystemTime, UNIX_EPOCH},
};

use thiserror::Error;
use url::{Host, Url};

pub use callback::{AuthorizationCode, Callback, parse_callback_url};
pub use device::DeviceCode;
pub use oauth::{LoginTokens, OAuthEndpoints, Pkce, parse_access_jwt};
pub use provider::CodexProvider;
pub use store::{AuthStatus, AuthStore, FreshToken};

pub const CODEX_PROVIDER_ID: &str = "openai-codex";
pub const CODEX_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex";

pub fn valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid provider ID")]
    ProviderId,
    #[error("openai-codex is subscription-only and does not accept API keys")]
    SubscriptionOnly,
    #[error("API key must be non-empty and contain no ASCII control characters")]
    ApiKey,
    #[error("signed out of openai-codex; run ion login")]
    SignedOut,
    #[error("{0}; run ion login")]
    ReLoginRequired(&'static str),
    #[error("unsafe auth storage: {0}")]
    UnsafeStorage(&'static str),
    #[error("auth storage I/O: {0}")]
    Storage(#[from] io::Error),
    #[error("invalid OAuth endpoint")]
    Endpoint,
    #[error("{0} must be a plain HTTP loopback URL without credentials, query, or fragment")]
    Override(&'static str),
    #[error("OAuth HTTP {status}{}", error_suffix(*.code))]
    Http {
        status: u16,
        code: Option<&'static str>,
    },
    #[error("OAuth transport failed")]
    Transport,
    #[error("invalid OAuth response")]
    Response,
    #[error("invalid OAuth callback; paste the full callback URL for this login")]
    Callback,
    #[error("OAuth authorization failed{}", error_suffix(*.0))]
    Authorization(Option<&'static str>),
    #[error("OAuth loopback listener failed: {0}")]
    Listen(io::Error),
    #[error("OAuth login timed out")]
    Timeout,
}

impl AuthError {
    fn refresh_rejected(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status: 400 | 401,
                ..
            } | Self::Http {
                status: 100..=499,
                code: Some(
                    "invalid_grant"
                        | "refresh_token_reused"
                        | "refresh_token_expired"
                        | "refresh_token_invalidated"
                ),
                ..
            }
        )
    }
}

fn error_suffix(code: Option<&str>) -> String {
    code.map_or_else(String::new, |s| format!(" ({s})"))
}

fn oauth_code(s: &str) -> Option<&'static str> {
    [
        "invalid_grant",
        "invalid_request",
        "invalid_client",
        "unauthorized_client",
        "access_denied",
        "temporarily_unavailable",
        "server_error",
        "slow_down",
        "expired_token",
        "refresh_token_reused",
        "refresh_token_expired",
        "refresh_token_invalidated",
    ]
    .into_iter()
    .find(|&code| code == s)
}

pub fn codex_endpoint_override() -> Result<Option<Url>, AuthError> {
    loopback_override("ION_CODEX_ENDPOINT")
}

fn loopback_override(name: &'static str) -> Result<Option<Url>, AuthError> {
    match env::var(name) {
        Ok(s) => Url::parse(&s)
            .ok()
            .filter(|url| plain_base(url) && http_loopback(url))
            .map(Some)
            .ok_or(AuthError::Override(name)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(AuthError::Override(name)),
    }
}

fn plain_base(url: &Url) -> bool {
    url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && !url.cannot_be_a_base()
}

fn http_loopback(url: &Url) -> bool {
    url.scheme() == "http"
        && match url.host() {
            Some(Host::Domain("localhost")) => true,
            Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
            Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
            _ => false,
        }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
