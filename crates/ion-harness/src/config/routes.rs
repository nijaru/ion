use std::{collections::HashSet, io};

use ion_ai::{Effort, http::WireFormat};
use serde::{Deserialize, Serialize};

use super::{Config, PROVIDERS, Pricing, Provider, Route, catalog_models};

crate::object::config_object!(Connection, SavedModel);

/// One explicit connection. A provider ID can have several connections, but
/// each provider/model pair must belong to exactly one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Connection {
    pub id: String,
    pub endpoint: String,
    pub wire: WireFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_token_field: Option<String>,
    pub models: Vec<SavedModel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct SavedModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_reasoning: Option<ion_ai::codec::chat::Reasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_efforts: Option<Vec<Effort>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
}

/// Everything that identifies a connection, independent of its models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ConnectionKey<'a> {
    pub provider: &'a str,
    pub endpoint: &'a str,
    pub wire: WireFormat,
    pub api_key_env: Option<&'a str>,
    pub chat_token_field: Option<&'a str>,
}

impl ConnectionKey<'_> {
    pub fn same_api(self, other: Self) -> bool {
        self.wire == other.wire
            && self.api_key_env == other.api_key_env
            && self.chat_token_field == other.chat_token_field
    }

    /// Never inherit another model's limits, pricing or effort.
    pub fn route(self, model: impl Into<String>) -> Route {
        Route {
            wire: self.wire,
            api_key_env: self.api_key_env.map(str::to_owned),
            chat_token_field: self.chat_token_field.map(str::to_owned),
            ..Route::new(self.provider, model, self.endpoint)
        }
    }
}

impl Connection {
    pub fn key(&self) -> ConnectionKey<'_> {
        ConnectionKey {
            provider: &self.id,
            endpoint: &self.endpoint,
            wire: self.wire,
            api_key_env: self.api_key_env.as_deref(),
            chat_token_field: self.chat_token_field.as_deref(),
        }
    }

    pub(super) fn resolve(&self, model: &SavedModel) -> Route {
        Route {
            chat_reasoning: model.chat_reasoning,
            context_window: model.context_window,
            reported_context_window: model.reported_context_window,
            pricing: model.pricing,
            default_effort: model.default_effort,
            enabled_efforts: model.enabled_efforts.clone(),
            fast: model.fast,
            ..self.key().route(&model.id)
        }
    }
}

impl Route {
    pub fn connection(&self) -> ConnectionKey<'_> {
        ConnectionKey {
            provider: &self.provider,
            endpoint: &self.endpoint,
            wire: self.wire,
            api_key_env: self.api_key_env.as_deref(),
            chat_token_field: self.chat_token_field.as_deref(),
        }
    }
}

impl Config {
    pub fn active(&self) -> Option<Route> {
        let (provider, model) = self
            .default_model
            .as_deref()
            .or(self.last_model.as_deref())?
            .split_once('/')?;
        self.route(provider, model)
    }

    fn saved(&self, provider: &str, model: &str) -> Option<(&Connection, &SavedModel)> {
        self.providers
            .iter()
            .filter(|p| p.id == provider)
            .find_map(|p| p.models.iter().find(|m| m.id == model).map(|m| (p, m)))
    }

    pub fn route(&self, provider: &str, model: &str) -> Option<Route> {
        self.saved(provider, model).map(|(p, m)| p.resolve(m))
    }

    /// Reopening a session must not infer a custom connection from a sibling.
    pub fn bound_route(&self, provider: &str, model: &str) -> Option<Route> {
        self.route(provider, model)
            .or_else(|| Provider::find(provider).map(|p| p.route(model)))
    }

    pub fn routes(&self) -> impl Iterator<Item = Route> + '_ {
        self.providers
            .iter()
            .flat_map(|p| p.models.iter().map(|m| p.resolve(m)))
    }

    /// Saved routes take precedence over the built-in catalog.
    pub fn catalog(&self) -> impl Iterator<Item = Route> + '_ {
        self.routes().chain(PROVIDERS.iter().flat_map(move |p| {
            catalog_models(p.id)
                .iter()
                .filter(move |model| self.saved(p.id, model.id).is_none())
                .map(move |model| p.route(model.id))
        }))
    }

    pub(super) fn check_lists(&self) -> io::Result<()> {
        let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
        crate::selection::check_defaults(&self.default_tools)?;
        self.check_acp()?;
        if let Some(i) = self.enabled_models.iter().position(|p| p.trim().is_empty()) {
            return Err(invalid(format!(
                "enabled_models[{i}]: expected a non-empty model pattern"
            )));
        }
        let mut models = HashSet::new();
        let mut connections = HashSet::new();
        for (i, p) in self.providers.iter().enumerate() {
            if p.models.is_empty() {
                return Err(invalid(format!(
                    "providers[{i}].models: expected at least one model"
                )));
            }
            for m in &p.models {
                if m.chat_reasoning.is_some()
                    && (p.wire != WireFormat::ChatCompletions || Provider::find(&p.id).is_some())
                {
                    return Err(invalid(format!(
                        "{}/{}: chat_reasoning requires a custom chat connection",
                        p.id, m.id
                    )));
                }
                if let Some(levels) = &m.enabled_efforts {
                    let allowed = p.resolve(m).efforts();
                    if levels.is_empty()
                        || levels.len() != allowed.levels().count()
                        || m.default_effort.is_some_and(|e| !allowed.contains(e))
                    {
                        return Err(invalid(format!(
                            "{}/{}: enabled_efforts must contain distinct supported levels and include any default_effort",
                            p.id, m.id
                        )));
                    }
                }
                if !models.insert((&p.id, &m.id)) {
                    return Err(invalid(format!(
                        "duplicate route {}/{} in providers",
                        p.id, m.id
                    )));
                }
            }
            if !connections.insert(p.key()) {
                return Err(invalid(format!(
                    "providers[{i}]: duplicate connection for {}; combine its models",
                    p.id
                )));
            }
        }
        for (field, id) in [
            ("default_model", &self.default_model),
            ("last_model", &self.last_model),
        ] {
            if let Some(id) = id
                && !self.acp_id(id)
                && id
                    .split_once('/')
                    .and_then(|(p, m)| self.route(p, m))
                    .is_none()
            {
                return Err(invalid(format!("{field}: unknown saved route {id}")));
            }
        }
        Ok(())
    }

    pub fn select_route(&mut self, route: Route) {
        self.last_model = None;
        self.default_model = Some(format!("{}/{}", route.provider, route.model));
        self.update_route(route);
    }

    /// Refresh only the selected connection. A worker follows a shared
    /// endpoint move only if it belonged to this connection on both sides.
    /// Merely moving an independent worker into the group isn't consent.
    pub(crate) fn select_connection(&mut self, disk: &Config, model: &ion_ai::ModelRef) {
        let (provider, name) = (&model.provider.0, &model.model.0);
        // A provider ID cannot belong to both a peer and a native connection.
        if let Some(old) = self
            .acp
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(provider))
        {
            self.disable_acp(&old.id.clone());
        }
        if let Some(peer) = disk.acp.iter().find(|p| p.id == *provider) {
            self.providers
                .retain(|p| !p.id.eq_ignore_ascii_case(provider));
            self.acp.push(peer.clone());
            self.acp_preferences.extend(
                disk.acp_preferences
                    .iter()
                    .filter(|p| {
                        p.model
                            .split_once('/')
                            .is_some_and(|(id, _)| id == provider)
                    })
                    .cloned(),
            );
            return;
        }
        let Some((selected, _)) = disk.saved(provider, name) else {
            return;
        };
        let siblings: HashSet<_> = self
            .saved(provider, name)
            .into_iter()
            .flat_map(|(old, _)| old.models.iter().map(|m| m.id.clone()))
            .collect();
        for entry in &selected.models {
            if entry.id == *name || siblings.contains(&entry.id) {
                self.update_route(selected.resolve(entry));
            }
        }
    }

    pub fn update_route(&mut self, route: Route) {
        let model = SavedModel {
            id: route.model.clone(),
            chat_reasoning: route.chat_reasoning,
            context_window: route.context_window,
            reported_context_window: route.reported_context_window,
            pricing: route.pricing,
            default_effort: route.default_effort,
            enabled_efforts: route.enabled_efforts.clone(),
            fast: route.fast,
        };
        // Rebinding one model must not change the connection of its siblings.
        for p in self.providers.iter_mut().filter(|p| p.id == route.provider) {
            if let Some(i) = p.models.iter().position(|m| m.id == model.id) {
                if p.key() == route.connection() {
                    p.models[i] = model;
                    return;
                }
                p.models.remove(i);
                break;
            }
        }
        self.providers.retain(|p| !p.models.is_empty());
        if let Some(p) = self
            .providers
            .iter_mut()
            .find(|p| p.key() == route.connection())
        {
            p.models.push(model);
        } else {
            self.providers.push(Connection {
                id: route.provider,
                endpoint: route.endpoint,
                wire: route.wire,
                api_key_env: route.api_key_env,
                chat_token_field: route.chat_token_field,
                models: vec![model],
            });
        }
    }
}
