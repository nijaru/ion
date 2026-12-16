use std::time::{Instant, SystemTime};

use ion_session::{Clock, InstantMs, WallMs};

#[derive(Debug)]
pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now_mono(&self) -> InstantMs {
        InstantMs(self.0.elapsed().as_millis() as u64)
    }

    fn now_wall(&self) -> WallMs {
        WallMs(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |n| n.as_millis() as u64),
        )
    }
}
