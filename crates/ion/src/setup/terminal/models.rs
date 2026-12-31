use std::collections::{BTreeMap, BTreeSet};

use ion_harness::{
    auth::{AuthStore, CODEX_PROVIDER_ID},
    config::{PROVIDERS, Route, catalog_models},
};
use ion_tui::PickerRow;

use super::{Setup, discover::Cache};
use crate::setup::peer;

impl Setup {
    pub(super) fn model_rows(
        &self,
        config: ion_harness::config::Config,
        cache: &Cache,
    ) -> ion_ui::ModelCatalog {
        let mut facts = BTreeMap::<String, ion_ui::ModelFacts>::new();
        let mut offline = Vec::new();
        let mut seen = BTreeSet::new();
        let cfg = &config;
        let mut cached: Vec<_> = self.temporary_route(cfg).into_iter().collect();
        let mut conflicts = Vec::new();
        for ((provider, model), route) in cache.candidates(cfg) {
            match route {
                Some(route) => {
                    if let Some(n) = route.reported_context_window {
                        facts.entry(route_key(route)).or_default().context = Some(n);
                    }
                    cached.push(route.clone());
                }
                None => conflicts.push(format!("{provider}/{model}")),
            }
        }
        let codex = AuthStore::new(self.home.clone()).status().is_usable();
        let resolve = self.home.catalog_resolver();
        let mut rows: Vec<_> = cfg
            .routes()
            .chain(cached)
            .filter(|r| !r.provider.is_empty())
            .map(|route| (route_key(&route), route))
            .filter(|(id, _)| seen.insert(id.clone()))
            .map(|(id, route)| {
                let info = facts.entry(id.clone()).or_default();
                info.connection = Some(connection(&route));
                info.controls = Some(self.opts.meta(cfg, Some(&route)));
                // Inferred custom controls are available on Right. Don't force
                // an extra confirmation for an otherwise unconfigured route.
                info.quick_select = ion_harness::config::Provider::find(&route.provider).is_none()
                    && route.enabled_efforts.is_none()
                    && route.chat_reasoning.is_none();
                info.context = route
                    .context_window
                    .or(info.context)
                    .or_else(|| route.effective_context_window());
                PickerRow {
                    label: id.clone(),
                    id,
                    available: (route.provider != CODEX_PROVIDER_ID || codex)
                        && resolve(&route).is_some(),
                }
            })
            .collect();
        for provider in &cfg.acp {
            let restriction = self.opts.peer_restriction(provider);
            let catalog = self.opts.live.catalog(&self.home, provider);
            let mut routes = catalog.iter().flat_map(|c| c.routes()).peekable();
            if routes.peek().is_none() {
                // Listing a configured peer is offline even before the first refresh.
                let id = format!("{}/{}", provider.id, ion_agent::AGENT_DEFAULT_MODEL);
                let info = facts.entry(id.clone()).or_default();
                info.restriction = restriction;
                info.controls = Some(peer::controls(cfg, &id, None));
                rows.push(PickerRow {
                    label: id.clone(),
                    id,
                    available: restriction.is_none(),
                });
            }
            for route in routes {
                let id = format!("{}/{}", route.provider.id, route.model);
                let info = facts.entry(id.clone()).or_default();
                info.restriction = restriction;
                info.controls = Some(peer::controls(cfg, &id, route.enabled_efforts));
                rows.push(PickerRow {
                    label: id.clone(),
                    id,
                    available: restriction.is_none(),
                });
            }
        }
        for id in conflicts {
            seen.insert(id.clone());
            facts.entry(id.clone()).or_default().connection_conflict = true;
            rows.push(PickerRow {
                label: id.clone(),
                id,
                available: false,
            });
        }
        for p in &PROVIDERS {
            let ready = if p.is_subscription() {
                codex
            } else {
                self.home
                    .provider_credential(p)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.ready())
            };
            for entry in catalog_models(p.id) {
                let id = format!("{}/{}", p.id, entry.id);
                let info = facts.entry(id.clone()).or_default();
                info.released = entry.release_date.map(str::to_owned);
                if !seen.insert(id.clone()) {
                    continue;
                }
                let route = p.route(entry.id);
                info.connection = Some(connection(&route));
                info.controls = Some(self.opts.meta(cfg, Some(&route)));
                info.context = Some(entry.context_window);
                let target = if ready { &mut rows } else { &mut offline };
                target.push(PickerRow {
                    label: id.clone(),
                    id,
                    available: ready,
                });
            }
        }
        let mut agents = std::collections::BTreeSet::new();
        let mut agent_owners = std::collections::BTreeMap::new();
        for p in config.acp {
            if let Ok(identity) = super::super::peer::identity(&p) {
                agent_owners.insert(p.id.clone(), identity);
            }
            agents.insert(p.id);
        }
        ion_ui::ModelCatalog {
            agents,
            agent_owners,
            rows,
            offline,
            facts,
            saved: config.enabled_models,
            default_model: config.default_model,
        }
    }
}

pub(super) fn connection(route: &Route) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(serde_json::json!(route.connection()).to_string()).into()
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
