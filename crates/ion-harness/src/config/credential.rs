use std::env;

use ion_ai::http::Endpoint;
use serde::Serialize;

use super::{ConfigError, IonHome, Provider, Route};
use crate::auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Credential {
    pub env: String,
    pub present: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saved: bool,
}

/// Non-secret availability data for a single `models` render.
pub struct CatalogCredentials {
    pub codex: AuthStatus,
    saved: std::collections::BTreeSet<String>,
    present: std::collections::HashMap<String, bool>,
}

impl CatalogCredentials {
    pub fn saved_providers(self) -> impl Iterator<Item = String> {
        self.saved.into_iter()
    }

    pub fn route(&mut self, route: &Route) -> Result<Option<Credential>, ConfigError> {
        route.endpoint()?;
        Ok(self.get(&route.provider, route.credential_env()))
    }

    pub fn get(&mut self, provider: &str, env: Option<&str>) -> Option<Credential> {
        let saved = self.saved.contains(provider);
        let present = env.is_some_and(|name| {
            *self
                .present
                .entry(name.into())
                .or_insert_with(|| key(name).is_some())
        });
        Credential::describe(provider, env, saved, present)
    }
}

impl Credential {
    fn describe(provider: &str, env: Option<&str>, saved: bool, present: bool) -> Option<Self> {
        (provider != CODEX_PROVIDER_ID && (env.is_some() || saved)).then(|| Self {
            env: env.unwrap_or_default().into(),
            present,
            saved,
        })
    }

    pub fn ready(&self) -> bool {
        self.present || self.saved
    }
}

/// Logout may keep an environment override, never a stored or anonymous fallback.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Credentials {
    Current,
    EnvironmentOnly,
}

impl IonHome {
    pub fn validate_api_key_login(&self, provider: &str) -> Result<(), ConfigError> {
        let cfg = self.load()?;
        // A provider-scoped key applies to every route with that provider ID.
        for route in cfg.routes().filter(|r| r.provider == provider) {
            route
                .endpoint()?
                .validate_authenticated_url()
                .map_err(|_| {
                    ConfigError::Route(
                        "API key login requires HTTPS for non-loopback routes".into(),
                    )
                })?;
        }
        Ok(())
    }

    pub fn catalog_credentials(&self) -> Result<CatalogCredentials, ConfigError> {
        let (codex, keys) = AuthStore::new(self.clone()).snapshot()?;
        Ok(CatalogCredentials {
            codex,
            saved: keys.into_keys().collect(),
            present: Default::default(),
        })
    }

    pub fn provider_credential(&self, p: &Provider) -> Result<Option<Credential>, ConfigError> {
        self.credential(p.id, p.api_key_env)
    }

    pub fn route_credential(&self, r: &Route) -> Result<Option<Credential>, ConfigError> {
        r.endpoint()?;
        self.credential(&r.provider, r.credential_env())
    }

    fn credential(
        &self,
        provider: &str,
        env: Option<&str>,
    ) -> Result<Option<Credential>, ConfigError> {
        if provider == CODEX_PROVIDER_ID {
            return Ok(None);
        }
        let saved = self.saved_key(provider)?.is_some();
        Ok(Credential::describe(
            provider,
            env,
            saved,
            env.and_then(key).is_some(),
        ))
    }

    pub fn resolve_endpoint(&self, route: &Route) -> Result<Endpoint, ConfigError> {
        self.bind_endpoint(route, Credentials::Current)
            .map(|(ep, _)| ep)
    }

    /// Return the variable actually used, without rereading the environment
    /// or inspecting the saved key when an override won.
    pub fn bind_endpoint<'a>(
        &self,
        route: &'a Route,
        credentials: Credentials,
    ) -> Result<(Endpoint, Option<&'a str>), ConfigError> {
        resolve(route, credentials, || self.saved_key(&route.provider))
    }

    /// Evaluate a picker against one auth snapshot. Validate the actual
    /// endpoint and headers, but never return a client or key to the UI.
    pub fn catalog_availability(&self) -> impl Fn(&Route) -> bool {
        let snapshot = AuthStore::new(self.clone()).snapshot();
        move |route| {
            if route.provider == CODEX_PROVIDER_ID
                && !snapshot
                    .as_ref()
                    .is_ok_and(|(status, _)| status.is_usable())
            {
                return false;
            }
            resolve(route, Credentials::Current, || {
                snapshot
                    .as_ref()
                    .map(|(_, keys)| keys.get(&route.provider).cloned())
                    .map_err(|_| ConfigError::Route("cannot read saved credentials".into()))
            })
            .is_ok()
        }
    }

    /// Share saved keys within one catalog render or discovery pass only.
    /// Model requests must bind fresh credentials.
    pub fn catalog_resolver(&self) -> impl Fn(&Route) -> Option<Endpoint> + '_ {
        let saved = std::cell::OnceCell::new();
        move |route| {
            resolve(route, Credentials::Current, || {
                match saved.get_or_init(|| AuthStore::new(self.clone()).api_keys()) {
                    Ok(keys) => Ok(keys.get(&route.provider).cloned()),
                    Err(_) => Err(ConfigError::Route("cannot read saved credentials".into())),
                }
            })
            .ok()
            .map(|(ep, _)| ep)
        }
    }

    fn saved_key(&self, provider: &str) -> Result<Option<String>, ConfigError> {
        Ok(AuthStore::new(self.clone()).api_key(provider)?)
    }
}

fn resolve(
    route: &Route,
    credentials: Credentials,
    saved: impl FnOnce() -> Result<Option<String>, ConfigError>,
) -> Result<(Endpoint, Option<&str>), ConfigError> {
    let mut ep = route.endpoint()?;
    let env = route
        .credential_env()
        .filter(|_| route.provider != CODEX_PROVIDER_ID);
    ep.api_key = env.and_then(key);
    let source = if ep.api_key.is_some() {
        env
    } else {
        if credentials == Credentials::EnvironmentOnly {
            return Err(ConfigError::Route("credentials removed".into()));
        }
        if route.provider != CODEX_PROVIDER_ID {
            ep.api_key = saved()?;
            if let Some(name) = env.filter(|_| ep.api_key.is_none()) {
                return Err(ConfigError::Credential(name.into()));
            }
        }
        None
    };
    ep.validate()?;
    Ok((ep, source))
}

fn key(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.trim().is_empty())
}
