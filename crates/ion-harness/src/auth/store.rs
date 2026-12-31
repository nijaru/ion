mod file;
mod refresh;
use super::{AuthError, CODEX_PROVIDER_ID, LoginTokens, valid_provider_id};
use crate::config::IonHome;
use refresh::{NO_REFRESH, relogin_reason};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, sync::Arc};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum AuthStatus {
    Ready { account_id: String, expires_at: u64 },
    RefreshDue { account_id: String, expires_at: u64 },
    SignedOut,
    ReLoginRequired(String),
    UnsafeStorage(String),
}

impl AuthStatus {
    pub fn is_usable(&self) -> bool {
        matches!(self, Self::Ready { .. } | Self::RefreshDue { .. })
    }

    pub fn label(&self) -> String {
        match self {
            Self::Ready { .. } => "ready",
            Self::RefreshDue { .. } => "refresh due",
            Self::SignedOut => "signed out (run ion login)",
            Self::ReLoginRequired(reason) => {
                return format!(
                    "re-login required: {} (run ion login)",
                    relogin_reason(reason)
                );
            }
            Self::UnsafeStorage(_) => "unsafe storage (check auth.json)",
        }
        .into()
    }
}

#[derive(Clone)]
pub struct AuthStore {
    home: IonHome,
    gate: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    openai_codex: Option<CodexRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    api_keys: BTreeMap<String, String>,
}

impl Document {
    fn empty() -> Self {
        Self {
            version: 1,
            openai_codex: None,
            api_keys: BTreeMap::new(),
        }
    }

    fn validate(&self) -> Result<(), AuthError> {
        if self.version != 1
            || self.openai_codex.as_ref().is_some_and(|rec| {
                rec.access_token.trim().is_empty() || rec.account_id.trim().is_empty()
            })
            || self.api_keys.iter().any(|(id, key)| {
                check_provider(id).is_err() || !valid_key(key) || key.trim() != key
            })
        {
            return Err(AuthError::UnsafeStorage("invalid auth.json"));
        }
        Ok(())
    }
}

fn check_provider(id: &str) -> Result<(), AuthError> {
    if id == CODEX_PROVIDER_ID {
        Err(AuthError::SubscriptionOnly)
    } else if !valid_provider_id(id) {
        Err(AuthError::ProviderId)
    } else {
        Ok(())
    }
}

fn valid_key(key: &str) -> bool {
    !key.trim().is_empty() && !key.bytes().any(|b| b.is_ascii_control())
}

#[derive(Serialize, Deserialize)]
struct CodexRecord {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    account_id: String,
    generation: u64,
    refresh_in_flight: Option<RefreshFence>,
    relogin_required: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct RefreshFence {
    generation: u64,
}

pub struct FreshToken {
    pub access_token: String,
    pub account_id: String,
}

impl fmt::Debug for FreshToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FreshToken").finish_non_exhaustive()
    }
}

impl fmt::Debug for CodexRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexRecord")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl CodexRecord {
    fn refresh_due(self) -> AuthStatus {
        AuthStatus::RefreshDue {
            account_id: self.account_id,
            expires_at: self.expires_at,
        }
    }

    fn new(tok: LoginTokens, generation: u64) -> Self {
        Self {
            access_token: tok.access_token,
            refresh_token: tok.refresh_token,
            expires_at: tok.expires_at,
            account_id: tok.account_id,
            generation,
            refresh_in_flight: None,
            relogin_required: None,
        }
    }
}

impl AuthStore {
    pub fn new(home: IonHome) -> Self {
        Self {
            home,
            gate: Arc::default(),
        }
    }

    pub fn status(&self) -> AuthStatus {
        self.snapshot()
            .map(|(status, _)| status)
            .unwrap_or_else(|err| match err {
                AuthError::UnsafeStorage(reason) => AuthStatus::UnsafeStorage(reason.into()),
                _ => AuthStatus::UnsafeStorage("cannot read auth.json".into()),
            })
    }

    pub(crate) fn snapshot(&self) -> Result<(AuthStatus, BTreeMap<String, String>), AuthError> {
        let mut doc = self.read()?;
        let Some(mut rec) = doc.openai_codex else {
            return Ok((AuthStatus::SignedOut, doc.api_keys));
        };
        if rec.refresh_in_flight.is_some() {
            // A provider may bind the account while another writer is busy.
            // ensure_fresh rechecks the fence under the lock before use.
            if self.refresh_busy()? {
                return Ok((rec.refresh_due(), doc.api_keys));
            }
            // The writer may have finished since the first read.
            doc = self.read()?;
            let Some(latest) = doc.openai_codex else {
                return Ok((AuthStatus::SignedOut, doc.api_keys));
            };
            rec = latest;
        }
        let status = if let Some(reason) = rec.relogin() {
            AuthStatus::ReLoginRequired(reason.into())
        } else if rec.is_fresh() {
            AuthStatus::Ready {
                account_id: rec.account_id,
                expires_at: rec.expires_at,
            }
        } else if rec.refresh_token.is_empty() {
            AuthStatus::ReLoginRequired(NO_REFRESH.into())
        } else {
            rec.refresh_due()
        };
        Ok((status, doc.api_keys))
    }

    pub async fn save_login(&self, tok: LoginTokens) -> Result<(), AuthError> {
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let mut doc = self.read()?;
        let generation = doc
            .openai_codex
            .as_ref()
            .map_or(Ok(1), CodexRecord::next_generation)?;
        doc.openai_codex = Some(CodexRecord::new(tok, generation));
        self.save(&doc)
    }

    pub async fn logout(&self) -> Result<bool, AuthError> {
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let mut doc = self.read()?;
        let removed = doc.openai_codex.take().is_some();
        self.remove(&doc, removed)
    }

    pub async fn save_api_key(&self, provider: &str, key: String) -> Result<(), AuthError> {
        check_provider(provider)?;
        if !valid_key(&key) {
            return Err(AuthError::ApiKey);
        }
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let mut doc = self.read()?;
        doc.api_keys.insert(provider.into(), key.trim().into());
        self.save(&doc)
    }

    pub async fn remove_api_key(&self, provider: &str) -> Result<bool, AuthError> {
        check_provider(provider)?;
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let mut doc = self.read()?;
        let removed = doc.api_keys.remove(provider).is_some();
        self.remove(&doc, removed)
    }

    pub fn api_key(&self, provider: &str) -> Result<Option<String>, AuthError> {
        check_provider(provider)?;
        Ok(self.api_keys()?.remove(provider))
    }

    pub(crate) fn api_keys(&self) -> Result<BTreeMap<String, String>, AuthError> {
        Ok(self.read()?.api_keys)
    }

    /// Logout lists stored records, even if subscription refresh is unavailable.
    pub fn saved_logins(&self) -> Result<(bool, Vec<String>), AuthError> {
        let doc = self.read()?;
        Ok((
            doc.openai_codex.is_some(),
            doc.api_keys.into_keys().collect(),
        ))
    }

    pub fn saved_api_keys(&self) -> Result<Vec<String>, AuthError> {
        self.saved_logins().map(|(_, keys)| keys)
    }

    pub fn has_codex_record(&self) -> Result<bool, AuthError> {
        Ok(self.read()?.openai_codex.is_some())
    }
}
