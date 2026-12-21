use reqwest::header::HeaderMap;

use super::{HttpClient, WireFormat};
use crate::{QuotaFeed, QuotaSource, QuotaWindow};

impl HttpClient {
    /// Only enable on a client bound to a single account. A generic transport
    /// can serve requests with different credentials and must not share limits.
    pub fn with_quota(mut self) -> Self {
        if self.wire == WireFormat::CodexResponses {
            self.quota = Some(QuotaSource::default());
        }
        self
    }

    pub fn quota(&self) -> Option<QuotaFeed> {
        self.quota.as_ref().map(QuotaSource::feed)
    }
}

pub(super) fn parse(headers: &HeaderMap) -> Vec<QuotaWindow> {
    // Slot order doesn't imply duration. Some accounts only have a weekly window.
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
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
        .collect()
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
        let valid = parse(&h)[1];
        assert_eq!(valid.used_percent, 12.5);
        for value in ["NaN", "inf", "101", "-1", ""] {
            h.insert("x-codex-primary-used-percent", value.parse().unwrap());
            assert_eq!(parse(&h), [valid]);
        }
        h.append("x-codex-secondary-reset-at", "1".parse().unwrap());
        assert!(parse(&h).is_empty());
    }
}
