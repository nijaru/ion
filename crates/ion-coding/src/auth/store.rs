mod file;

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    sync::{Arc, LazyLock},
};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};

use crate::config::IonHome;
use file::{check_file, open_options, sync_dir};

use super::{AuthError, CODEX_PROVIDER_ID, LoginTokens, OAuthEndpoints, now, valid_provider_id};

const LIMIT: u64 = 256 * 1024;
const LEEWAY: u64 = 5 * 60;
const UNCERTAIN: &str = "refresh outcome uncertain";
const REJECTED: &str = "refresh credentials rejected";
const REUSED: &str = "refresh token reused";
const EXPIRED: &str = "refresh token expired";
const REVOKED: &str = "refresh token revoked";
const INVALID_GRANT: &str = "refresh grant invalid";
const CHANGED: &str = "ChatGPT account changed during refresh";
const NO_REFRESH: &str = "no refresh credentials";

static REFRESHES: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::channel(0).0);

struct Refresh;

impl Refresh {
    fn register() -> Self {
        REFRESHES.send_modify(|n| *n += 1);
        Self
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        REFRESHES.send_modify(|n| *n -= 1);
    }
}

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

    fn relogin(&self) -> Option<&'static str> {
        if self.refresh_in_flight.is_some() {
            return Some(UNCERTAIN);
        }
        self.relogin_required.as_deref().map(relogin_reason)
    }

    fn is_fresh(&self) -> bool {
        self.expires_at > now().saturating_add(LEEWAY)
    }

    fn token(&self) -> FreshToken {
        FreshToken {
            access_token: self.access_token.clone(),
            account_id: self.account_id.clone(),
        }
    }

    fn next_generation(&self) -> Result<u64, AuthError> {
        self.generation
            .checked_add(1)
            .ok_or(AuthError::UnsafeStorage("invalid auth generation"))
    }
}

fn relogin_reason(reason: &str) -> &'static str {
    // Neither the issuer nor a hand-edited auth.json can supply diagnostic text.
    [
        UNCERTAIN,
        REJECTED,
        REUSED,
        EXPIRED,
        REVOKED,
        INVALID_GRANT,
        CHANGED,
        NO_REFRESH,
    ]
    .into_iter()
    .find(|&s| s == reason)
    .unwrap_or("credentials need reauthorization")
}

fn refresh_rejection(err: AuthError) -> Option<&'static str> {
    let AuthError::Http {
        status: status @ 400..=499,
        code,
    } = err
    else {
        return None;
    };
    match code {
        Some("refresh_token_reused") => Some(REUSED),
        Some("refresh_token_expired") => Some(EXPIRED),
        Some("refresh_token_revoked" | "refresh_token_invalidated") => Some(REVOKED),
        Some("invalid_grant") => Some(INVALID_GRANT),
        _ if matches!(status, 400 | 401) => Some(REJECTED),
        _ => None,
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
        match self.read().map(|doc| doc.openai_codex) {
            Ok(Some(rec)) => {
                if let Some(reason) = rec.relogin() {
                    AuthStatus::ReLoginRequired(reason.into())
                } else if rec.is_fresh() {
                    AuthStatus::Ready {
                        account_id: rec.account_id,
                        expires_at: rec.expires_at,
                    }
                } else if rec.refresh_token.is_empty() {
                    AuthStatus::ReLoginRequired(NO_REFRESH.into())
                } else {
                    AuthStatus::RefreshDue {
                        account_id: rec.account_id,
                        expires_at: rec.expires_at,
                    }
                }
            }
            Ok(None) => AuthStatus::SignedOut,
            Err(AuthError::UnsafeStorage(reason)) => AuthStatus::UnsafeStorage(reason.into()),
            Err(_) => AuthStatus::UnsafeStorage("cannot read auth.json".into()),
        }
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
        Ok(self.read()?.api_keys.remove(provider))
    }

    pub fn saved_api_keys(&self) -> Result<Vec<String>, AuthError> {
        Ok(self.read()?.api_keys.into_keys().collect())
    }

    pub fn has_codex_record(&self) -> Result<bool, AuthError> {
        Ok(self.read()?.openai_codex.is_some())
    }

    fn remove(&self, doc: &Document, removed: bool) -> Result<bool, AuthError> {
        if doc.openai_codex.is_none() && doc.api_keys.is_empty() {
            match fs::remove_file(self.home.path().join("auth.json")) {
                Ok(()) => self.sync_dir()?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        } else if removed {
            self.save(doc)?;
        }
        Ok(removed)
    }

    /// Waits for detached redemptions after request producers have stopped.
    pub async fn drain_in_flight() {
        let mut rx = REFRESHES.subscribe();
        let _ = rx.wait_for(|n| *n == 0).await;
    }

    pub async fn ensure_fresh(
        &self,
        stale_access_token: Option<&str>,
        expected_account: Option<&str>,
        endpoints: &OAuthEndpoints,
    ) -> Result<FreshToken, AuthError> {
        if expected_account.is_none()
            && stale_access_token.is_none()
            && let Some(rec) = self.read()?.openai_codex
            && rec.is_fresh()
            && rec.relogin().is_none()
        {
            return Ok(rec.token());
        }
        let gate = self.gate.clone().lock_owned().await;
        let lock = self.lock().await?;
        let doc = self.read()?;
        let rec = doc.openai_codex.as_ref().ok_or(AuthError::SignedOut)?;
        if expected_account.is_some_and(|account| account != rec.account_id) {
            return Err(AuthError::AccountChanged);
        }
        if let Some(reason) = rec.relogin() {
            return Err(AuthError::ReLoginRequired(reason));
        }
        if rec.is_fresh() && stale_access_token.is_none_or(|old| old != rec.access_token) {
            return Ok(rec.token());
        }
        if rec.refresh_token.is_empty() {
            return Err(AuthError::ReLoginRequired(NO_REFRESH));
        }
        let store = self.clone();
        let endpoints = endpoints.clone();
        // Stop drops only the join handle; the request deadline bounds the lock's custody.
        let refresh = Refresh::register();
        tokio::spawn(async move {
            let _refresh = refresh;
            let (_gate, _lock) = (gate, lock);
            store.redeem(doc, &endpoints).await
        })
        .await
        .map_err(|_| io::Error::other("auth refresh task failed"))?
    }

    async fn redeem(
        &self,
        mut doc: Document,
        endpoints: &OAuthEndpoints,
    ) -> Result<FreshToken, AuthError> {
        let rec = doc.openai_codex.as_mut().ok_or(AuthError::SignedOut)?;
        let generation = rec.next_generation()?;
        let client = endpoints.client()?;
        rec.refresh_in_flight = Some(RefreshFence { generation });
        // A crash or unacknowledged redemption must never be replayed.
        self.save(&doc)?;
        #[expect(
            clippy::expect_used,
            reason = "saving the fence does not mutate the document"
        )]
        let rec = doc.openai_codex.as_mut().expect("fenced record exists");
        let reason = match endpoints.refresh(&client, &rec.refresh_token).await {
            Ok(tok) if tok.account_id == rec.account_id => {
                let rec = doc.openai_codex.insert(CodexRecord::new(tok, generation));
                let token = rec.token();
                self.save(&doc)?;
                return Ok(token);
            }
            Ok(_) => CHANGED,
            Err(err) => refresh_rejection(err).ok_or(AuthError::ReLoginRequired(UNCERTAIN))?,
        };
        rec.refresh_in_flight = None;
        rec.relogin_required = Some(reason.into());
        self.save(&doc)?;
        Err(AuthError::ReLoginRequired(reason))
    }

    fn read(&self) -> Result<Document, AuthError> {
        let path = self.home.path().join("auth.json");
        match path.symlink_metadata() {
            Ok(meta) => check_file(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::empty()),
            Err(_) => return Err(AuthError::UnsafeStorage("cannot inspect auth.json")),
        }
        let file = match open_options().read(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::empty()),
            Err(_) => return Err(AuthError::UnsafeStorage("cannot open auth.json")),
        };
        let meta = file
            .metadata()
            .map_err(|_| AuthError::UnsafeStorage("cannot inspect auth.json"))?;
        check_file(&meta)?;
        let mut buf = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut buf)
            .map_err(|_| AuthError::UnsafeStorage("cannot read auth.json"))?;
        if buf.len() as u64 > LIMIT {
            return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
        }
        let doc: Document = serde_json::from_slice(&buf)
            .map_err(|_| AuthError::UnsafeStorage("invalid auth.json"))?;
        doc.validate()?;
        Ok(doc)
    }

    async fn lock(&self) -> Result<File, AuthError> {
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            ion_core::sqlite::create_private_dir_all(home.path())?;
            let path = home.path().join("auth.lock");
            match path.symlink_metadata() {
                Ok(meta) => check_file(&meta)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            let mut opts = open_options();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            check_file(&file.metadata()?)?;
            file.lock()?;
            Ok(file)
        })
        .await
        .map_err(|_| io::Error::other("auth lock task failed"))?
    }

    fn save(&self, doc: &Document) -> Result<(), AuthError> {
        doc.validate()?;
        let buf = serde_json::to_vec(doc)
            .map_err(|_| AuthError::UnsafeStorage("cannot encode auth.json"))?;
        if buf.len() as u64 > LIMIT {
            return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(self.home.path())?;
        let meta = tmp.as_file().metadata()?;
        check_file(&meta)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o777 != 0o600 {
                return Err(AuthError::UnsafeStorage(
                    "temporary auth file must have mode 0600",
                ));
            }
        }
        tmp.write_all(&buf)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.home.path().join("auth.json"))
            .map_err(|err| err.error)?;
        self.sync_dir()
    }

    fn sync_dir(&self) -> Result<(), AuthError> {
        sync_dir(self.home.path())?;
        Ok(())
    }
}
