use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaWindow {
    pub minutes: u32,
    pub used_percent: f64,
    pub reset_unix: u64,
}

/// Passive account telemetry. Readers retain only immutable snapshots, never
/// a lock, provider, or queue of observations.
#[derive(Clone, Default)]
pub struct QuotaFeed {
    windows: Arc<Mutex<Arc<[QuotaWindow]>>>,
}

impl std::fmt::Debug for QuotaFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.latest().fmt(f)
    }
}

impl QuotaFeed {
    pub fn latest(&self) -> Arc<[QuotaWindow]> {
        self.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Clone, Default)]
pub struct QuotaSource(QuotaFeed);

impl QuotaSource {
    pub fn feed(&self) -> QuotaFeed {
        self.0.clone()
    }

    pub fn publish(&self, windows: Vec<QuotaWindow>) {
        let snapshot: Arc<[QuotaWindow]> = windows.into();
        let mut current = self.0.windows.lock().unwrap_or_else(|e| e.into_inner());
        if *current != snapshot {
            *current = snapshot;
        }
    }
}
