use std::collections::{BTreeMap, BTreeSet};

use ion_coding::{
    auth::{AuthStore, CODEX_PROVIDER_ID},
    config::{PROVIDERS, Route, catalog_models},
};
use ion_tui::PickerRow;

use super::Host;

impl Host<'_> {
    pub(super) fn model_rows(&self) -> Result<ion_tui::ModelCatalog, String> {
        let mut windows = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let s = self.setup;
        let cfg = &s.home.load().map_err(|err| err.to_string())?;
        let mut cached = Vec::new();
        let mut conflicts = Vec::new();
        {
            let cache = self
                .discovered
                .lock()
                .map_err(|_| "Model cache unavailable")?;
            for ((provider, model), route) in cache.candidates(cfg) {
                match route {
                    Some(route) => {
                        if let Some(n) = route.context_window {
                            windows.insert(route_key(route), n);
                        }
                        cached.push(route.clone());
                    }
                    None => conflicts.push(format!("{provider}/{model}")),
                }
            }
        }
        let codex = AuthStore::new(s.home.clone()).status().is_usable();
        let available = |route: &Route| {
            (route.provider != CODEX_PROVIDER_ID || codex) && s.home.resolve_endpoint(route).is_ok()
        };
        let mut rows: Vec<_> = cfg
            .routes()
            .chain(&cached)
            .filter(|r| !r.provider.is_empty())
            .map(|route| (route_key(route), route))
            .filter(|(id, _)| seen.insert(id.clone()))
            .map(|(id, route)| {
                if let Some(n) = route.effective_context_window() {
                    windows.insert(id.clone(), n);
                }
                PickerRow {
                    label: id.clone(),
                    id,
                    available: available(route),
                }
            })
            .collect();
        for id in conflicts {
            seen.insert(id.clone());
            rows.push(PickerRow {
                label: format!("{id} · endpoint conflict: ion use"),
                id,
                available: false,
            });
        }
        for p in &PROVIDERS {
            let ready = if p.is_subscription() {
                codex
            } else {
                s.home
                    .provider_credential(p)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.ready())
            };
            if !ready {
                continue;
            }
            for (model, n) in catalog_models(p.id) {
                let id = format!("{}/{model}", p.id);
                if seen.insert(id.clone()) {
                    windows.insert(id.clone(), *n);
                    rows.push(PickerRow {
                        label: id.clone(),
                        id,
                        available: ready,
                    });
                }
            }
        }
        Ok(ion_tui::ModelCatalog { rows, windows })
    }
}

pub(super) fn extend_catalog(rows: &mut Vec<PickerRow<String>>) {
    let mut seen: BTreeSet<_> = rows.iter().map(|r| r.id.clone()).collect();
    for p in &PROVIDERS {
        for (model, _) in catalog_models(p.id) {
            let id = format!("{}/{model}", p.id);
            if seen.insert(id.clone()) {
                rows.push(PickerRow {
                    label: id.clone(),
                    id,
                    available: false,
                });
            }
        }
    }
}

pub(super) fn route_key(route: &Route) -> String {
    format!("{}/{}", route.provider, route.model)
}

pub(super) fn known_provider(provider: &str, rows: &[PickerRow<String>]) -> bool {
    super::super::known_provider(
        provider,
        rows.iter()
            .filter_map(|r| r.id.split_once('/').map(|(p, _)| p)),
    )
}

pub(super) fn cycle_order(
    mut rows: Vec<PickerRow<String>>,
    patterns: &[String],
) -> Vec<PickerRow<String>> {
    // Persisting a discovered route moves it into the saved list, not the cycle order.
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if patterns.is_empty() {
        return rows;
    }
    // A qualified choice must not also select a different provider's literal model ID.
    let matchers: Vec<_> = patterns
        .iter()
        .map(|p| {
            let p = p.trim().to_ascii_lowercase();
            let qualified = p
                .split_once('/')
                .is_some_and(|(provider, _)| known_provider(provider, &rows));
            let collision = qualified
                && !p.contains('*')
                && rows
                    .iter()
                    .filter(|r| r.id.eq_ignore_ascii_case(&p))
                    .nth(1)
                    .is_some();
            (p, qualified, collision)
        })
        .collect();
    let mut groups = vec![Vec::new(); patterns.len()];
    let mut matched = vec![false; patterns.len()];
    for row in rows {
        let id = row.id.to_ascii_lowercase();
        let model = id.split_once('/').map_or(id.as_str(), |(_, m)| m);
        let mut first = None;
        for (i, (p, qualified, collision)) in matchers.iter().enumerate() {
            if *collision && row.id != patterns[i].trim() {
                continue;
            }
            if matches_pattern(p, &id) || (!qualified && matches_pattern(p, model)) {
                matched[i] = true;
                first.get_or_insert(i);
            }
        }
        if let Some(i) = first {
            groups[i].push(row);
        }
    }
    for (i, pattern) in patterns.iter().enumerate() {
        if !matched[i] {
            groups[i].push(PickerRow {
                id: pattern.clone(),
                label: format!("pattern: {pattern}"),
                available: false,
            });
        }
    }
    groups.into_iter().flatten().collect()
}

// '*' is the only wildcard.
fn matches_pattern(pattern: &str, id: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return id == pattern;
    };
    let Some(tail) = id.strip_prefix(first) else {
        return false;
    };
    let (middle, last) = rest
        .rsplit_once('*')
        .map_or((None, rest), |(m, l)| (Some(m), l));
    let Some(mut tail) = tail.strip_suffix(last) else {
        return false;
    };
    if let Some(middle) = middle {
        for part in middle.split('*').filter(|s| !s.is_empty()) {
            let Some((_, after)) = tail.split_once(part) else {
                return false;
            };
            tail = after;
        }
    }
    true
}

#[test]
fn qualified_scope_wins_even_when_the_route_is_unavailable() {
    let rows = [
        "local/test",
        "peer/local/test",
        "peer/local/other",
        "peer/vendor/model",
        "other/text",
    ]
    .into_iter()
    .map(|id| PickerRow {
        id: id.into(),
        label: id.into(),
        available: id != "local/test",
    })
    .collect();
    let rows = cycle_order(
        rows,
        &[
            "LOCAL/test".into(),
            "local/*".into(),
            "vendor/model".into(),
            "te*t".into(),
        ],
    );
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["local/test", "peer/vendor/model", "other/text"]
    );
}
