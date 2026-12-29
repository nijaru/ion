use std::{fmt, time::Duration};

use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use tokio::time::{sleep, timeout};
use url::Url;

use super::{AuthError, LoginTokens, OAuthEndpoints, oauth::checked_body};

const DEVICE_WAIT: Duration = Duration::from_secs(15 * 60);

#[derive(Deserialize)]
pub struct DeviceCode {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    interval: Option<Interval>,
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCode").finish_non_exhaustive()
    }
}

impl DeviceCode {
    pub fn user_code(&self) -> &str {
        &self.user_code
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Interval {
    Seconds(u64),
    Text(String),
}

impl Interval {
    fn seconds(&self) -> Option<u64> {
        match self {
            Self::Seconds(n) => Some(*n),
            Self::Text(s) => s.parse().ok(),
        }
        .filter(|&n| n > 0)
    }
}

#[test]
fn zero_poll_intervals_use_the_default() -> Result<(), serde_json::Error> {
    for value in [json!(0), json!("0")] {
        let interval: Interval = serde_json::from_value(value)?;
        assert_eq!(interval.seconds(), None);
    }
    Ok(())
}

#[derive(Deserialize)]
struct DeviceGrant {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

impl OAuthEndpoints {
    pub fn device_verification_url(&self) -> Url {
        self.url("codex/device")
    }

    pub async fn request_device_code(&self) -> Result<DeviceCode, AuthError> {
        let resp = self
            .client()?
            .post(self.url("api/accounts/deviceauth/usercode"))
            .json(&json!({"client_id": self.client_id}))
            .send()
            .await
            .map_err(|_| AuthError::Transport)?;
        let code: DeviceCode =
            serde_json::from_slice(&checked_body(resp).await?).map_err(|_| AuthError::Response)?;
        if code.device_auth_id.trim().is_empty()
            || !(1..=64).contains(&code.user_code.len())
            || !code
                .user_code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(AuthError::Response);
        }
        Ok(code)
    }

    pub async fn finish_device(&self, code: DeviceCode) -> Result<LoginTokens, AuthError> {
        self.finish_device_with_timeout(code, DEVICE_WAIT).await
    }

    pub async fn finish_device_with_timeout(
        &self,
        code: DeviceCode,
        wait: Duration,
    ) -> Result<LoginTokens, AuthError> {
        let client = self.client()?;
        let interval = code
            .interval
            .as_ref()
            .and_then(Interval::seconds)
            .unwrap_or(5);
        let delay = Duration::from_secs(interval.min(DEVICE_WAIT.as_secs()));
        let body = json!({"device_auth_id": code.device_auth_id, "user_code": code.user_code});
        let url = self.url("api/accounts/deviceauth/token");
        let grant: DeviceGrant = timeout(wait.min(DEVICE_WAIT), async {
            loop {
                let resp = client
                    .post(url.clone())
                    .json(&body)
                    .send()
                    .await
                    .map_err(|_| AuthError::Transport)?;
                if matches!(resp.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
                    sleep(delay).await;
                    continue;
                }
                return serde_json::from_slice(&checked_body(resp).await?)
                    .map_err(|_| AuthError::Response);
            }
        })
        .await
        .map_err(|_| AuthError::Timeout)??;
        if [
            &grant.authorization_code,
            &grant.code_challenge,
            &grant.code_verifier,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err(AuthError::Response);
        }
        self.exchange_code(
            &client,
            &grant.authorization_code,
            &grant.code_verifier,
            self.url("deviceauth/callback").as_str(),
        )
        .await
    }
}
