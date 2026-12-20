use std::collections::HashSet;

use super::{Config, PROVIDERS, Provider, Route, catalog_models};

impl Config {
    pub fn route(&self, provider: &str, model: &str) -> Option<&Route> {
        self.routes()
            .find(|r| r.provider == provider && r.model == model)
    }

    /// Resolve an existing binding without inferring a custom connection from
    /// another model. Reopening a session must not recreate a removed binding.
    pub fn bound_route(&self, provider: &str, model: &str) -> Option<Route> {
        self.route(provider, model)
            .cloned()
            .or_else(|| Provider::find(provider).map(|p| p.route(model)))
    }

    pub fn routes(&self) -> impl Iterator<Item = &Route> {
        self.active.iter().chain(&self.routes)
    }

    /// Saved routes take precedence over the built-in catalog.
    pub fn catalog(&self) -> impl Iterator<Item = Route> + '_ {
        self.routes()
            .cloned()
            .chain(PROVIDERS.iter().flat_map(move |p| {
                catalog_models(p.id)
                    .iter()
                    .filter(move |model| self.route(p.id, model.id).is_none())
                    .map(move |model| p.route(model.id))
            }))
    }

    pub(super) fn check_lists(&self) -> std::io::Result<()> {
        crate::selection::check_defaults(&self.default_tools)?;
        if let Some(i) = self.enabled_models.iter().position(|p| p.trim().is_empty()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("enabled_models[{i}]: expected a non-empty model pattern"),
            ));
        }
        let mut seen = HashSet::new();
        for route in self.routes() {
            if !seen.insert((&route.provider, &route.model)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "duplicate route {}/{} in routes",
                        route.provider, route.model
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn select_route(&mut self, route: Route) {
        self.routes.retain(|r| !r.same_model(&route));
        if let Some(previous) = self.active.take()
            && !previous.same_model(&route)
        {
            self.routes.push(previous);
        }
        self.active = Some(route);
    }

    pub fn update_route(&mut self, route: Route) {
        if let Some(saved) = self
            .active
            .iter_mut()
            .chain(&mut self.routes)
            .find(|r| r.same_model(&route))
        {
            *saved = route;
        } else {
            self.routes.push(route);
        }
    }
}

impl Route {
    fn same_model(&self, other: &Self) -> bool {
        self.provider == other.provider && self.model == other.model
    }
}
