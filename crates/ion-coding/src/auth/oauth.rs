use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ion_wire::http::build_client;
use reqwest::{Client, Response, redirect::Policy};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::{Url, form_urlencoded};
use uuid::Uuid;

use super::{
    AuthError, AuthorizationCode, http_loopback, loopback_override, now, oauth_code, plain_base,
};

const ISSUER: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const BODY_LIMIT: usize = 256 * 1024;

#[derive(Clone)]
pub struct OAuthEndpoints {
    issuer: Url,
    pub(super) client_id: String,
}

impl fmt::Debug for OAuthEndpoints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthEndpoints").finish_non_exhaustive()
    }
}

impl Default for OAuthEndpoints {
    #[expect(
        clippy::expect_used,
        reason = "the official issuer is a literal base URL"
    )]
    fn default() -> Self {
        Self {
            issuer: Url::parse(ISSUER).expect("official issuer URL"),
            client_id: CLIENT_ID.into(),
        }
    }
}

impl OAuthEndpoints {
    pub fn from_env() -> Result<Self, AuthError> {
        let mut out = Self::default();
        if let Some(issuer) = loopback_override("ION_OAUTH_ISSUER")? {
            out.issuer = issuer;
        }
        Ok(out)
    }

    pub fn new(issuer: &str, client_id: impl Into<String>) -> Result<Self, AuthError> {
        let issuer = Url::parse(issuer).map_err(|_| AuthError::Endpoint)?;
        if !plain_base(&issuer) || (issuer.scheme() != "https" && !http_loopback(&issuer)) {
            return Err(AuthError::Endpoint);
        }
        Ok(Self {
            issuer,
            client_id: client_id.into(),
        })
    }

    #[expect(clippy::expect_used, reason = "all issuers are validated base URLs")]
    pub(super) fn url(&self, path: &str) -> Url {
        let mut url = self.issuer.clone();
        url.path_segments_mut()
            .expect("validated base URL")
            .pop_if_empty()
            .extend(path.split('/'));
        url
    }

    pub(super) fn client(&self) -> Result<Client, AuthError> {
        build_client(|mut b| {
            b = b
                .redirect(Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30));
            if http_loopback(&self.issuer) {
                b = b.no_proxy().resolve_to_addrs(
                    "localhost",
                    &[
                        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                    ],
                );
            }
            b
        })
        .map_err(|_| AuthError::Transport)
    }

    pub async fn exchange(
        &self,
        code: AuthorizationCode,
        pkce: &Pkce,
        redirect_uri: &str,
    ) -> Result<LoginTokens, AuthError> {
        self.exchange_code(&self.client()?, &code.0, &pkce.verifier, redirect_uri)
            .await
    }

    pub(super) async fn exchange_code(
        &self,
        client: &Client,
        code: &str,
        verifier: &str,
        redirect: &str,
    ) -> Result<LoginTokens, AuthError> {
        self.token(
            client,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &self.client_id),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", redirect),
            ],
            None,
        )
        .await
    }

    pub(super) async fn refresh(
        &self,
        client: &Client,
        refresh: &str,
    ) -> Result<LoginTokens, AuthError> {
        self.token(
            client,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &self.client_id),
                ("refresh_token", refresh),
            ],
            Some(refresh),
        )
        .await
    }

    async fn token(
        &self,
        client: &Client,
        fields: &[(&str, &str)],
        previous: Option<&str>,
    ) -> Result<LoginTokens, AuthError> {
        let data = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish();
        let resp = client
            .post(self.url("oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(data)
            .send()
            .await
            .map_err(|_| AuthError::Transport)?;
        let doc: TokenResponse =
            serde_json::from_slice(&checked_body(resp).await?).map_err(|_| AuthError::Response)?;
        let (account_id, exp) = parse_access_jwt(&doc.access_token)?;
        let expires_at = match doc.expires_in {
            Some(secs) => now().checked_add(secs),
            None => exp,
        }
        .ok_or(AuthError::Response)?;
        let refresh_token = doc
            .refresh_token
            .filter(|s| !s.is_empty())
            .or_else(|| previous.map(str::to_owned))
            .ok_or(AuthError::Response)?;
        Ok(LoginTokens {
            access_token: doc.access_token,
            refresh_token,
            expires_at,
            account_id,
        })
    }
}

pub struct Pkce {
    verifier: String,
    challenge: String,
    state: String,
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pkce").finish_non_exhaustive()
    }
}

impl Pkce {
    pub fn generate() -> Self {
        let verifier = random_urlsafe::<4>();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
            state: random_urlsafe::<2>(),
        }
    }

    pub fn state(&self) -> &str {
        &self.state
    }

    pub fn authorize_url(&self, oauth: &OAuthEndpoints, redirect_uri: &str) -> Url {
        let mut url = oauth.url("oauth/authorize");
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &oauth.client_id),
            ("redirect_uri", redirect_uri),
            ("scope", "openid profile email offline_access"),
            ("code_challenge", &self.challenge),
            ("code_challenge_method", "S256"),
            ("state", &self.state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "ion"),
        ]);
        url
    }
}

fn random_urlsafe<const N: usize>() -> String {
    URL_SAFE_NO_PAD
        .encode(std::array::from_fn::<_, N, _>(|_| Uuid::new_v4().into_bytes()).as_flattened())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

pub struct LoginTokens {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) expires_at: u64,
    pub(super) account_id: String,
}

impl fmt::Debug for LoginTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginTokens").finish_non_exhaustive()
    }
}

pub fn parse_access_jwt(token: &str) -> Result<(String, Option<u64>), AuthError> {
    let mut parts = token.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(AuthError::Response);
    };
    // This reads claims from a token obtained directly from the issuer; it does not verify a signature.
    let buf = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| AuthError::Response)?;
    let doc: Value = serde_json::from_slice(&buf).map_err(|_| AuthError::Response)?;
    let id = doc["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(AuthError::Response)?;
    Ok((id.into(), doc["exp"].as_u64()))
}

pub(super) async fn checked_body(resp: Response) -> Result<Vec<u8>, AuthError> {
    let status = resp.status();
    let body = read_body(resp).await;
    if !status.is_success() {
        let code = body.ok().and_then(|buf| {
            let doc: Value = serde_json::from_slice(&buf).ok()?;
            oauth_code(
                doc["error"]
                    .as_str()
                    .or_else(|| doc["error"]["code"].as_str())?,
            )
        });
        return Err(AuthError::Http {
            status: status.as_u16(),
            code,
        });
    }
    body
}

async fn read_body(mut resp: Response) -> Result<Vec<u8>, AuthError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| AuthError::Transport)? {
        if chunk.len() > BODY_LIMIT - buf.len() {
            return Err(AuthError::Response);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}
