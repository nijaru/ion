use super::{Endpoint, HttpClient, Secrets, endpoint::validate_url, invalid};
use crate::{Request, WireError, WireFormat, codec::anthropic};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};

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

pub(super) fn default_scope_headers() -> Vec<HeaderName> {
    // Codex accounts must partition replay even without explicit declarations.
    vec![HeaderName::from_static("chatgpt-account-id")]
}

impl HttpClient {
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

        if self.chat_reasoning.is_none()
            && self.scope_headers.len() == 1
            && !self.headers.contains_key(&self.scope_headers[0])
        {
            return None;
        }
        let mut names: Vec<_> = self.scope_headers.iter().collect();
        names.sort_unstable_by_key(|name| name.as_str());
        let mut hash = Sha256::new();
        hash.update(b"ion routing headers v1\0");
        if let Some(format) = self.chat_reasoning {
            serde_json::to_writer(&mut hash, &format).ok()?;
        }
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

    pub(super) fn scope(
        &self,
        account: Option<&str>,
        headers: &HeaderMap,
    ) -> Option<crate::ReplayScope> {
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
        // A synthetic partition key, not a header sent over the wire.
        let format;
        if let Some(reasoning) = self.chat_reasoning {
            format = serde_json::to_string(&reasoning).ok()?;
            declared.push((":chat-reasoning", vec![format.as_str()]));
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

    pub(super) fn transport_headers(
        &self,
        req: &Request,
        auth: &RequestAuth,
    ) -> Result<(HeaderMap, Secrets), WireError> {
        self.feature_headers(req, auth, req.native_summary.is_some())
    }

    pub(super) fn feature_headers(
        &self,
        req: &Request,
        auth: &RequestAuth,
        compact: bool,
    ) -> Result<(HeaderMap, Secrets), WireError> {
        let masked = self.validate_features(req)?;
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
                (compact, "compact-2026-09-04"),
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

    pub(super) fn request_headers(
        &self,
        auth: &RequestAuth,
    ) -> Result<(HeaderMap, Secrets), WireError> {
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
}

impl Endpoint {
    pub(super) fn headers(&self) -> Result<HeaderMap, WireError> {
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
                    .or_insert(HeaderValue::from_static(super::CODEX_ORIGINATOR));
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
