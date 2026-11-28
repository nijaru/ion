use std::time::Duration;

use ion_ai::BoxFuture;
use tokio::time::{Instant, sleep};

use super::{Clock, MonotonicTime};

/// The native default clock. Waiting requires a Tokio runtime with time enabled.
pub struct TokioClock {
    origin: Instant,
}

impl Default for TokioClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for TokioClock {
    fn now(&self) -> MonotonicTime {
        MonotonicTime::from_elapsed(self.origin.elapsed())
    }

    fn deadline_after(&self, duration: Duration) -> Option<MonotonicTime> {
        let now = Instant::now();
        now.checked_add(duration)?;
        MonotonicTime::from_elapsed(now.saturating_duration_since(self.origin))
            .checked_add(duration)
    }

    fn sleep_until(&self, deadline: MonotonicTime) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            loop {
                let remaining = deadline.saturating_duration_since(self.now());
                if remaining.is_zero() {
                    return;
                }
                // Tokio can substitute a nearer wakeup for a duration outside
                // its native range. Only the clock decides when the deadline arrived.
                sleep(remaining).await;
            }
        })
    }
}
