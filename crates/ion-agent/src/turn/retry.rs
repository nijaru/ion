use ion_ai::{Request, Response, WireError};
use ion_session::transcript::RetryProgress;
use std::{
    hash::{BuildHasher, RandomState},
    sync::Arc,
    time::Duration,
};

#[derive(Clone, Copy)]
pub struct RetryPolicy {
    pub max_retries: u8,
    pub initial_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_delay: Duration::from_millis(500),
        }
    }
}

impl RetryPolicy {
    /// Retry only transport failures. Input stays frozen while the host
    /// waits; neither the transport nor the timer needs a Send future.
    pub async fn request<S, W>(
        self,
        req: Request,
        mut send: impl FnMut(Arc<Request>) -> S,
        mut wait: impl FnMut(RetryProgress, Duration) -> W,
        cancelled: impl Fn() -> bool,
    ) -> Result<Response, WireError>
    where
        S: Future<Output = Result<Response, WireError>>,
        W: Future<Output = Result<(), WireError>>,
    {
        let req = Arc::new(req);
        let mut retry = 0;
        loop {
            if cancelled() {
                return Err(WireError::Transport("model work cancelled".into()));
            }
            if retry == self.max_retries {
                return send(req).await;
            }
            let out = send(Arc::clone(&req)).await;
            let Err(err) = out else { return out };
            if !err.is_retryable() || cancelled() {
                return Err(err);
            }
            let delay = match err.retry_after_ms() {
                Some(ms @ 0..=60_000) => Duration::from_millis(ms),
                Some(_) => return Err(err),
                None => backoff(self.initial_delay, retry),
            };
            wait(
                RetryProgress {
                    number: retry + 1,
                    limit: self.max_retries,
                    refused: matches!(err, WireError::ConnectionRefused(_)),
                },
                delay,
            )
            .await?;
            retry += 1;
        }
    }
}

fn backoff(base: Duration, retry: u8) -> Duration {
    let cap = Duration::from_secs(8);
    let delay = base.saturating_mul(1 << retry.min(4)).min(cap);
    let jitter = RandomState::new().hash_one(retry) % 21;
    (delay + delay * jitter as u32 / 100).min(cap)
}
