use std::fmt;

use ion_runtime::{ModelProvider, StreamFuture};
use ion_wire::{
    Request, WireError,
    http::{Endpoint, HttpClient, HttpRetryConfig, RequestAuth, WireFormat},
};

use super::{
    AuthError, AuthStatus, AuthStore, FreshToken, OAuthEndpoints, http_loopback, plain_base,
};

pub struct CodexProvider {
    store: AuthStore,
    oauth: OAuthEndpoints,
    client: HttpClient,
    account_id: String,
    identity: String,
}

impl fmt::Debug for CodexProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexProvider").finish_non_exhaustive()
    }
}

impl CodexProvider {
    pub fn new(
        store: AuthStore,
        oauth: OAuthEndpoints,
        endpoint: Endpoint,
    ) -> Result<Self, WireError> {
        if endpoint.wire != WireFormat::CodexResponses
            || endpoint.api_key.is_some()
            || !plain_base(&endpoint.base_url)
            || (endpoint.base_url.scheme() != "https" && !http_loopback(&endpoint.base_url))
        {
            return Err(WireError::Auth("invalid openai-codex endpoint".into()));
        }
        let status = store.status();
        let account_id = match status {
            AuthStatus::Ready { account_id, .. } | AuthStatus::RefreshDue { account_id, .. } => {
                account_id
            }
            _ => return Err(WireError::Auth(status.label().into())),
        };
        let identity =
            serde_json::json!([endpoint.base_url.as_str(), endpoint.wire, account_id]).to_string();
        let client = HttpClient::new(endpoint)?.with_retry(HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        });
        Ok(Self {
            store,
            oauth,
            client,
            account_id,
            identity,
        })
    }

    fn request_auth(&self, tok: &FreshToken) -> Result<RequestAuth, WireError> {
        if tok.account_id != self.account_id {
            return Err(WireError::Auth(
                "ChatGPT account changed; reopen the route to use the new account".into(),
            ));
        }
        Ok(RequestAuth {
            bearer: Some(tok.access_token.clone()),
            headers: vec![("chatgpt-account-id".into(), tok.account_id.clone())],
        })
    }
}

impl ModelProvider for CodexProvider {
    fn execution_identity(&self) -> &str {
        &self.identity
    }

    fn stream(&self, req: Request) -> StreamFuture<'_> {
        Box::pin(async move {
            let tok = self
                .store
                .ensure_fresh(None, &self.oauth)
                .await
                .map_err(auth_error)?;
            let out = self
                .client
                .stream_with_auth(&req, &self.request_auth(&tok)?)
                .await;
            if !matches!(&out, Err(err) if err.is_unauthorized()) {
                return out;
            }
            let tok = self
                .store
                .ensure_fresh(Some(&tok.access_token), &self.oauth)
                .await
                .map_err(auth_error)?;
            self.client
                .stream_with_auth(&req, &self.request_auth(&tok)?)
                .await
        })
    }
}

fn auth_error(err: AuthError) -> WireError {
    WireError::Auth(err.to_string())
}
