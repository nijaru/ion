use std::{collections::VecDeque, sync::Mutex, time::Duration};

use ion_ai::BoxFuture;
use tokio::sync::{Notify, watch};

use super::{Clock, MonotonicTime};

/// Manually advanced time. Each in-flight wait owns its subscription.
pub(crate) struct FakeClock {
    time: watch::Sender<MonotonicTime>,
    deadlines: Mutex<VecDeque<MonotonicTime>>,
    scheduled: Notify,
}

impl Default for FakeClock {
    fn default() -> Self {
        Self {
            time: watch::Sender::new(MonotonicTime::from_elapsed(Duration::ZERO)),
            deadlines: Mutex::default(),
            scheduled: Notify::new(),
        }
    }
}

impl FakeClock {
    pub(crate) fn advance(&self, by: Duration) {
        self.time
            .send_modify(|time| *time = time.checked_add(by).unwrap());
    }

    pub(crate) fn pending_sleeps(&self) -> usize {
        self.time.receiver_count()
    }

    pub(crate) async fn next_sleep(&self) -> MonotonicTime {
        loop {
            if let Some(deadline) = self.deadlines.lock().unwrap().pop_front() {
                return deadline;
            }
            self.scheduled.notified().await;
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> MonotonicTime {
        *self.time.borrow()
    }

    fn sleep_until(&self, deadline: MonotonicTime) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut time = self.time.subscribe();
            if *time.borrow() < deadline {
                self.deadlines.lock().unwrap().push_back(deadline);
                self.scheduled.notify_one();
                time.wait_for(|now| *now >= deadline).await.unwrap();
            }
        })
    }
}
