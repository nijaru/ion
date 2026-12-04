use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstantMs(pub u64);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WallMs(pub u64);

pub trait Clock: Send + Sync {
    fn now_mono(&self) -> InstantMs;
    fn now_wall(&self) -> WallMs;
}

#[derive(Debug, Default)]
pub struct FakeClock {
    mono: AtomicU64,
    wall: AtomicU64,
}

impl FakeClock {
    pub fn new(mono: InstantMs, wall: WallMs) -> Self {
        Self {
            mono: AtomicU64::new(mono.0),
            wall: AtomicU64::new(wall.0),
        }
    }

    pub fn advance_mono(&self, ms: u64) {
        let _ = self
            .mono
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |now| {
                Some(now.saturating_add(ms))
            });
    }

    pub fn set_wall(&self, wall: WallMs) {
        self.wall.store(wall.0, Ordering::Relaxed);
    }
}

impl Clock for FakeClock {
    fn now_mono(&self) -> InstantMs {
        InstantMs(self.mono.load(Ordering::Relaxed))
    }

    fn now_wall(&self) -> WallMs {
        WallMs(self.wall.load(Ordering::Relaxed))
    }
}
