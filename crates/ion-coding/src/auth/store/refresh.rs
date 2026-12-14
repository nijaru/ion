use super::{AuthError, AuthStore, CodexRecord, Document, FreshToken, RefreshFence};
use crate::auth::{OAuthEndpoints, now};
use std::{io, sync::LazyLock};
use tokio::sync::watch;

const LEEWAY: u64 = 5 * 60;
const UNCERTAIN: &str = "refresh outcome uncertain";
const REJECTED: &str = "refresh credentials rejected";
const REUSED: &str = "refresh token reused";
const EXPIRED: &str = "refresh token expired";
const REVOKED: &str = "refresh token revoked";
const INVALID_GRANT: &str = "refresh grant invalid";
const CHANGED: &str = "ChatGPT account changed during refresh";
pub(super) const NO_REFRESH: &str = "no refresh credentials";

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

impl CodexRecord {
    pub(super) fn relogin(&self) -> Option<&'static str> {
        if self.refresh_in_flight.is_some() {
            return Some(UNCERTAIN);
        }
        self.relogin_required.as_deref().map(relogin_reason)
    }

    pub(super) fn is_fresh(&self) -> bool {
        self.expires_at > now().saturating_add(LEEWAY)
    }

    fn token(&self) -> FreshToken {
        FreshToken {
            access_token: self.access_token.clone(),
            account_id: self.account_id.clone(),
        }
    }

    pub(super) fn next_generation(&self) -> Result<u64, AuthError> {
        self.generation
            .checked_add(1)
            .ok_or(AuthError::UnsafeStorage("invalid auth generation"))
    }
}

pub(super) fn relogin_reason(reason: &str) -> &'static str {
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
}
