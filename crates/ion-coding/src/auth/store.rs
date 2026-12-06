use std::{
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{config::IonHome, file::nofollow};

use super::{AuthError, LoginTokens, OAuthEndpoints, now};

const LIMIT: u64 = 256 * 1024;
const LEEWAY: u64 = 5 * 60;
const UNCERTAIN: &str = "refresh outcome uncertain";
const REJECTED: &str = "refresh credentials rejected";
const CHANGED: &str = "ChatGPT account changed during refresh";
const NO_REFRESH: &str = "no refresh credentials";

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

    pub fn label(&self) -> &'static str {
        match self {
            Self::Ready { .. } => "ready",
            Self::RefreshDue { .. } => "refresh due",
            Self::SignedOut => "signed out (run ion login)",
            Self::ReLoginRequired(_) => "re-login required (run ion login)",
            Self::UnsafeStorage(_) => "unsafe storage (check auth.json)",
        }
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
        if let Some(reason) = self.relogin_required.as_deref() {
            // The saved reason is untrusted input, not a diagnostic to echo.
            return Some(match reason {
                CHANGED => CHANGED,
                REJECTED => REJECTED,
                _ => "credentials need reauthorization",
            });
        }
        if self.refresh_in_flight.is_some() {
            return Some(UNCERTAIN);
        }
        None
    }

    fn is_fresh(&self) -> bool {
        self.expires_at > now().saturating_add(LEEWAY)
    }

    fn token(self) -> FreshToken {
        FreshToken {
            access_token: self.access_token,
            account_id: self.account_id,
        }
    }

    fn next_generation(&self) -> Result<u64, AuthError> {
        self.generation
            .checked_add(1)
            .ok_or(AuthError::UnsafeStorage("invalid auth generation"))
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
        match self.read() {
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
        let generation = self
            .read()?
            .as_ref()
            .map_or(Ok(1), CodexRecord::next_generation)?;
        self.save(&CodexRecord::new(tok, generation))
    }

    pub async fn logout(&self) -> Result<bool, AuthError> {
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let signed_in = self.read()?.is_some();
        match fs::remove_file(self.home.path().join("auth.json")) {
            Ok(()) => self.sync_dir()?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(signed_in)
    }

    pub async fn ensure_fresh(
        &self,
        stale_access_token: Option<&str>,
        endpoints: &OAuthEndpoints,
    ) -> Result<FreshToken, AuthError> {
        if stale_access_token.is_none()
            && let Some(rec) = self.read()?
            && rec.is_fresh()
            && rec.relogin().is_none()
        {
            return Ok(rec.token());
        }
        let _gate = self.gate.lock().await;
        let _lock = self.lock().await?;
        let mut rec = self.read()?.ok_or(AuthError::SignedOut)?;
        if let Some(reason) = rec.relogin() {
            return Err(AuthError::ReLoginRequired(reason));
        }
        if rec.is_fresh() && stale_access_token.is_none_or(|old| old != rec.access_token) {
            return Ok(rec.token());
        }
        if rec.refresh_token.is_empty() {
            return Err(AuthError::ReLoginRequired(NO_REFRESH));
        }
        let generation = rec.next_generation()?;
        let client = endpoints.client()?;
        rec.refresh_in_flight = Some(RefreshFence { generation });
        // A cancelled or unacknowledged redemption must never be replayed.
        self.save(&rec)?;
        let reason = match endpoints.refresh(&client, &rec.refresh_token).await {
            Ok(tok) if tok.account_id == rec.account_id => {
                let rec = CodexRecord::new(tok, generation);
                self.save(&rec)?;
                return Ok(rec.token());
            }
            Ok(_) => CHANGED,
            Err(err) if err.refresh_rejected() => REJECTED,
            Err(_) => return Err(AuthError::ReLoginRequired(UNCERTAIN)),
        };
        rec.refresh_in_flight = None;
        rec.relogin_required = Some(reason.into());
        self.save(&rec)?;
        Err(AuthError::ReLoginRequired(reason))
    }

    fn read(&self) -> Result<Option<CodexRecord>, AuthError> {
        let path = self.home.path().join("auth.json");
        match path.symlink_metadata() {
            Ok(meta) => check_file(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(AuthError::UnsafeStorage("cannot inspect auth.json")),
        }
        let file = match open_options().read(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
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
        if doc.version != 1
            || doc.openai_codex.as_ref().is_some_and(|rec| {
                rec.access_token.trim().is_empty() || rec.account_id.trim().is_empty()
            })
        {
            return Err(AuthError::UnsafeStorage("invalid auth.json"));
        }
        Ok(doc.openai_codex)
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

    fn save(&self, rec: &CodexRecord) -> Result<(), AuthError> {
        let doc = serde_json::json!({"version": 1, "openai_codex": rec});
        let buf = serde_json::to_vec(&doc)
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

fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Windows only supports flushing a directory via the volume, not its handle.
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    File::open(path)?.sync_all()
}

fn open_options() -> OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut opts = nofollow();
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        opts
    }
    #[cfg(not(windows))]
    nofollow()
}

fn check_file(meta: &Metadata) -> Result<(), AuthError> {
    if !meta.is_file() {
        return Err(AuthError::UnsafeStorage("auth files must be regular files"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must not be reparse points",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 || meta.mode() & 0o077 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must be private and not hard-linked",
            ));
        }
    }
    if meta.len() > LIMIT {
        return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
    }
    Ok(())
}
