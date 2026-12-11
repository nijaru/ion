use std::collections::HashSet;

use super::{Config, PROVIDERS, Route, catalog_models};

impl Config {
    pub fn route(&self, provider: &str, model: &str) -> Option<&Route> {
        self.active
            .iter()
            .chain(&self.routes)
            .find(|r| r.provider == provider && r.model == model)
    }

    pub fn routes(&self) -> impl Iterator<Item = &Route> {
        let mut seen = HashSet::new();
        self.active
            .iter()
            .chain(&self.routes)
            .filter(move |r| seen.insert((&r.provider, &r.model)))
    }

    /// Saved routes take precedence over the built-in catalog.
    pub fn catalog(&self) -> impl Iterator<Item = Route> + '_ {
        self.routes()
            .cloned()
            .chain(PROVIDERS.iter().flat_map(move |p| {
                catalog_models(p.id)
                    .iter()
                    .filter(move |(model, _)| self.route(p.id, model).is_none())
                    .map(move |(model, _)| p.route(*model))
            }))
    }

    pub fn model_in_scope(patterns: &[String], id: &str) -> bool {
        patterns.is_empty()
            || patterns.iter().any(|pattern| {
                let pattern = pattern.trim();
                let model = id.split_once('/').map_or(id, |(_, model)| model);
                matches_pattern(pattern, id) || matches_pattern(pattern, model)
            })
    }

    pub fn select_route(&mut self, route: Route) {
        // Older or hand-written configs may only have an active entry. Keep that
        // binding when switching away, even if routes holds an older copy.
        if let Some(prev) = self.active.take()
            && (prev.provider != route.provider || prev.model != route.model)
        {
            self.store_route(prev);
        }
        self.active = Some(route.clone());
        self.store_route(route);
    }

    pub fn update_route(&mut self, route: Route) {
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.provider == route.provider && r.model == route.model)
        {
            self.active = Some(route.clone());
        }
        self.store_route(route);
    }

    fn store_route(&mut self, route: Route) {
        if let Some(prev) = self
            .routes
            .iter_mut()
            .find(|r| r.provider == route.provider && r.model == route.model)
        {
            *prev = route;
        } else {
            self.routes.push(route);
        }
    }
}

// Model IDs are matched case-insensitively, with '*' as the only wildcard.
fn matches_pattern(pattern: &str, id: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let id = id.to_ascii_lowercase();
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
