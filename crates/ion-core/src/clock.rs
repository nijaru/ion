//! Host monotonic time for waits within a live operation.
use std::time::Duration;

use ion_ai::BoxFuture;

/// Elapsed time from a host-defined monotonic origin. Timestamps are only
/// comparable within the same clock and are never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonotonicTime(Duration);

impl MonotonicTime {
    pub const fn from_elapsed(elapsed: Duration) -> Self {
        Self(elapsed)
    }

    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }

    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

/// A host's monotonic clock and timer driver.
///
/// `now` must be nondecreasing. Waits use the same origin, complete at or
/// after their deadline, and release their timer on drop.
pub trait Clock: Send + Sync {
    fn now(&self) -> MonotonicTime;

    fn sleep_until(&self, deadline: MonotonicTime) -> BoxFuture<'_, ()>;

    /// Sample a deadline, allowing a timer driver to reject durations outside
    /// its supported range before admitting work that depends on the deadline.
    fn deadline_after(&self, duration: Duration) -> Option<MonotonicTime> {
        self.now().checked_add(duration)
    }
}

pub(crate) fn sleep(clock: &dyn Clock, duration: Duration) -> BoxFuture<'_, ()> {
    match clock.deadline_after(duration) {
        Some(deadline) => clock.sleep_until(deadline),
        None => Box::pin(std::future::pending()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod tokio_clock;
#[cfg(not(target_arch = "wasm32"))]
pub use tokio_clock::TokioClock;

#[cfg(test)]
pub(crate) mod test_clock;
