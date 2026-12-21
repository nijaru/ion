use reqwest::header::HeaderMap;
use tokio::sync::watch;

use super::{HttpClient, WireFormat};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaWindow {
    pub minutes: u32,
    pub used_percent: f64,
    pub reset_unix: u64,
}

pub type Quota = [Option<QuotaWindow>; 2];

/// A reader can keep snapshots but cannot hold a watch lock across provider I/O.
#[derive(Clone, Debug)]
pub struct QuotaFeed(watch::Receiver<Quota>);

impl QuotaFeed {
    pub fn new(rx: watch::Receiver<Quota>) -> Self {
        Self(rx)
    }

    pub fn latest(&self) -> Quota {
        *self.0.borrow()
    }

    pub fn take_changed(&mut self) -> bool {
        if !self.0.has_changed().unwrap_or(false) {
            return false;
        }
        self.0.mark_unchanged();
        true
    }
}

impl HttpClient {
    /// Only enable on a client bound to a single account. A generic transport
    /// can serve requests with different credentials and must not share limits.
    pub fn with_codex_quota(mut self) -> Self {
        if self.wire == WireFormat::CodexResponses {
            self.quota = Some(watch::Sender::new([None; 2]));
        }
        self
    }

    pub fn quota(&self) -> Option<QuotaFeed> {
        self.quota.as_ref().map(|tx| QuotaFeed::new(tx.subscribe()))
    }
}

pub(super) fn parse(headers: &HeaderMap) -> Quota {
    // Slot order doesn't imply duration. Some accounts only have a weekly window.
    ["primary", "secondary"].map(|slot| {
        let field = |name: &str| {
            let mut values = headers.get_all(format!("x-codex-{slot}-{name}")).iter();
            let value = values.next()?.to_str().ok()?;
            values.next().is_none().then_some(value)
        };
        let minutes = field("window-minutes")?.parse().ok()?;
        let used_percent = field("used-percent")?.parse().ok()?;
        let reset_unix = field("reset-at")?.parse().ok()?;
        (minutes > 0 && (0.0..=100.0).contains(&used_percent)).then_some(QuotaWindow {
            minutes,
            used_percent,
            reset_unix,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_or_ambiguous_fields_only_drop_the_affected_window() {
        let mut h = HeaderMap::new();
        for slot in ["primary", "secondary"] {
            for (name, value) in [
                ("used-percent", "12.5"),
                ("window-minutes", "10080"),
                ("reset-at", "1900000000"),
            ] {
                let key = format!("x-codex-{slot}-{name}")
                    .parse::<reqwest::header::HeaderName>()
                    .unwrap();
                h.insert(key, value.parse().unwrap());
            }
        }
        let valid = parse(&h)[1].unwrap();
        assert_eq!(valid.used_percent, 12.5);
        for value in ["NaN", "inf", "101", "-1", ""] {
            h.insert("x-codex-primary-used-percent", value.parse().unwrap());
            assert_eq!(parse(&h), [None, Some(valid)]);
        }
        h.append("x-codex-secondary-reset-at", "1".parse().unwrap());
        assert_eq!(parse(&h), [None; 2]);
    }
}
