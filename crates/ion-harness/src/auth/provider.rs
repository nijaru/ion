use std::fmt;

use ion_agent::{ModelProvider, StreamFuture};
use ion_ai::{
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
    efforts: Option<(String, ion_ai::EffortSet)>,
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
            _ => return Err(WireError::Auth(status.label())),
        };
        let identity =
            serde_json::json!([endpoint.base_url.as_str(), endpoint.wire, account_id]).to_string();
        // The account id rides per-request as a header; declare it so the
        // replay partition stays bound to the account it routes by.
        let client = HttpClient::new(endpoint)?
            .with_quota()
            .with_scope_headers(["chatgpt-account-id"])?
            .with_retry(HttpRetryConfig {
                max_retries: 0,
                ..HttpRetryConfig::default()
            });
        Ok(Self {
            store,
            oauth,
            client,
            account_id,
            identity,
            efforts: None,
        })
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn with_efforts(mut self, model: String, levels: ion_ai::EffortSet) -> Self {
        self.efforts = Some((model, levels));
        self
    }

    /// Fast changes the cost of execution. Recovery must not cross this boundary.
    pub fn with_priority(mut self, fast: bool) -> Self {
        if fast {
            self.client = self.client.with_codex_priority();
            self.identity.push_str(":priority");
        }
        self
    }

    fn request_auth(tok: &FreshToken) -> RequestAuth {
        RequestAuth {
            bearer: Some(tok.access_token.clone()),
            headers: vec![("chatgpt-account-id".into(), tok.account_id.clone())],
        }
    }
}

impl ModelProvider for CodexProvider {
    fn supports_effort(&self, model: &str, level: ion_ai::Effort) -> bool {
        if let Some((bound, levels)) = &self.efforts
            && bound == model
        {
            return levels.contains(level);
        }
        crate::config::Provider::find(super::CODEX_PROVIDER_ID)
            .is_some_and(|provider| provider.route(model).supports_effort(level))
    }

    fn quota(&self) -> Option<ion_ai::QuotaFeed> {
        self.client.quota()
    }

    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::CodexResponses)
    }

    fn replay_scope(&self) -> Option<ion_ai::ReplayScope> {
        self.client.replay_scope(Some(&self.account_id))
    }

    fn routing_identities(&self) -> (&str, &str) {
        (&self.identity, self.identity.trim_end_matches(":priority"))
    }

    fn execution_identity(&self) -> &str {
        &self.identity
    }

    fn stream(&self, req: std::sync::Arc<Request>) -> StreamFuture<'_> {
        Box::pin(async move {
            let tok = self
                .store
                .ensure_fresh(None, Some(&self.account_id), &self.oauth)
                .await
                .map_err(auth_error)?;
            let out = self
                .client
                .stream_with_auth(req.clone(), &Self::request_auth(&tok))
                .await;
            if !matches!(&out, Err(err) if err.is_unauthorized()) {
                return out;
            }
            let tok = self
                .store
                .ensure_fresh(Some(&tok.access_token), Some(&self.account_id), &self.oauth)
                .await
                .map_err(auth_error)?;
            self.client
                .stream_with_auth(req, &Self::request_auth(&tok))
                .await
        })
    }
}

fn auth_error(err: AuthError) -> WireError {
    WireError::Auth(err.to_string())
}
