use super::invalid;
use chrono::{DateTime, NaiveDate, Utc};
use ion_agent::ToolError;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(in crate::web) struct Domains {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(in crate::web) struct Dates {
    pub from: Option<String>,
    pub to: Option<String>,
}

pub(in crate::web) fn instant(raw: &str, end: bool) -> Option<DateTime<Utc>> {
    if raw.len() == 10 {
        let day = NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
        return Some(
            if end {
                day.and_hms_milli_opt(23, 59, 59, 999)?
            } else {
                day.and_hms_opt(0, 0, 0)?
            }
            .and_utc(),
        );
    }
    DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f%#z")
        .or_else(|_| DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M%#z"))
        .ok()
        .map(|d| d.to_utc())
}
impl Dates {
    pub fn any(&self) -> bool {
        self.from.is_some() || self.to.is_some()
    }
    pub fn bounds(&self) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        (
            self.from.as_deref().and_then(|s| instant(s, false)),
            self.to.as_deref().and_then(|s| instant(s, true)),
        )
    }
    fn validate(&mut self) -> Result<(), ToolError> {
        static DATE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}(?:T[0-9]{2}:[0-9]{2}(?::[0-5][0-9](?:\.[0-9]{1,3})?)?(?:Z|[+-][0-9]{2}:?[0-9]{2}))?$").unwrap_or_else(|_| unreachable!())
        });
        for value in [&mut self.from, &mut self.to].into_iter().flatten() {
            *value = value.trim().to_owned();
            if !DATE.is_match(value) || instant(value, false).is_none() {
                return Err(invalid(
                    "Expected YYYY-MM-DD or an ISO timestamp with timezone",
                ));
            }
        }
        if let (Some(start), Some(end)) = self.bounds()
            && start > end
        {
            return Err(invalid("date_range.from is later than date_range.to"));
        }
        Ok(())
    }
}
fn terms<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Terms {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Terms::deserialize(de)? {
        Terms::One(s) => vec![s],
        Terms::Many(v) => v,
    })
}
fn default_results() -> usize {
    8
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web) struct Request {
    #[serde(deserialize_with = "terms")]
    pub query: Vec<String>,
    pub objective: Option<String>,
    #[serde(default = "default_results")]
    pub max_results: usize,
    #[serde(default)]
    pub domains: Domains,
    #[serde(default)]
    pub date_range: Dates,
}
impl Domains {
    fn normalize(&mut self) -> Result<(), ToolError> {
        for list in [&mut self.include, &mut self.exclude] {
            if list.len() > 20 {
                return Err(invalid("At most 20 entries per filter"));
            }
            for item in list.iter_mut() {
                *item = item.trim().to_ascii_lowercase();
                if item.len() > 253
                    || !item.contains('.')
                    || !item.split('.').all(|s| {
                        !s.is_empty()
                            && !s.starts_with('-')
                            && !s.ends_with('-')
                            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                {
                    return Err(invalid(
                        "Expected a hostname without scheme, path, port or operators",
                    ));
                }
            }
            if list.iter().map(String::len).sum::<usize>() > 4096 {
                return Err(invalid("Filter exceeds 4096 bytes"));
            }
            let mut seen = HashSet::new();
            list.retain(|s| seen.insert(s.clone()));
        }
        if self.include.iter().any(|s| self.exclude.contains(s)) {
            return Err(invalid("Cannot both include and exclude the same entry"));
        }
        Ok(())
    }
}
impl Request {
    pub fn parse(value: Value) -> Result<Self, ToolError> {
        let mut r: Self = crate::args(value)?;
        for q in &mut r.query {
            *q = q.trim().to_owned();
        }
        if !(1..=3).contains(&r.query.len())
            || r.query.iter().any(String::is_empty)
            || r.query.iter().collect::<HashSet<_>>().len() != r.query.len()
            || r.query.iter().map(|q| q.chars().count()).sum::<usize>() > 2000
        {
            return Err(invalid(
                "Expected 1–3 distinct nonblank queries, at most 2,000 characters combined",
            ));
        }
        if !(1..=20).contains(&r.max_results) {
            return Err(invalid("Expected 1–20 results"));
        }
        if let Some(goal) = &mut r.objective {
            if goal.trim().is_empty() || goal.chars().count() > 2000 {
                return Err(invalid("Expected a public objective of 1–2000 characters"));
            }
            *goal = goal.trim().to_owned();
            if r.query.contains(goal) || *goal == r.query.join(" | ") {
                r.objective = None;
            }
        }
        r.domains.normalize()?;
        r.date_range.validate()?;
        Ok(r)
    }
    pub fn has_domains(&self) -> bool {
        !self.domains.include.is_empty() || !self.domains.exclude.is_empty()
    }
}
