use std::{future::Future, time::Duration};

use bytes::Bytes;
use url::Url;

use super::Incoming;
use crate::WireError;

#[derive(Debug, Clone, Copy)]
pub struct HttpRetryConfig {
    pub max_retries: u32,
    pub max_retry_delay_ms: u64,
}

impl Default for HttpRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            max_retry_delay_ms: 60_000,
        }
    }
}

pub(super) struct Retries {
    cfg: HttpRetryConfig,
    used: u32,
}

impl Retries {
    pub(super) fn new(cfg: HttpRetryConfig) -> Self {
        Self { cfg, used: 0 }
    }

    pub(super) async fn send<F, Fut>(
        &mut self,
        send: &mut F,
        url: Url,
        body: Bytes,
    ) -> Result<Incoming, WireError>
    where
        F: FnMut(Url, Bytes) -> Fut,
        Fut: Future<Output = Result<Incoming, WireError>>,
    {
        loop {
            if self.used == self.cfg.max_retries {
                return send(url, body).await;
            }
            match send(url.clone(), body.clone()).await {
                Err(err)
                    if matches!(
                        err,
                        WireError::RateLimit { .. }
                            | WireError::Transport(_)
                            | WireError::ConnectionRefused(_)
                    ) =>
                {
                    let delay = err
                        .retry_after_ms()
                        .map(Duration::from_millis)
                        .unwrap_or_else(|| {
                            crate::retry_backoff(Duration::from_millis(500), self.used, 0)
                        });
                    if delay > Duration::from_millis(self.cfg.max_retry_delay_ms) {
                        return Err(err);
                    }
                    self.used += 1;
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                out => return out,
            }
        }
    }
}
