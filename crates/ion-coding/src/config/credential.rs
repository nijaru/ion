use std::env;

use ion_wire::http::Endpoint;
use serde::Serialize;

use super::{ConfigError, IonHome, Provider, Route};
use crate::auth::{AuthStore, CODEX_PROVIDER_ID};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Credential {
    pub env: String,
    pub present: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saved: bool,
}

impl Credential {
    pub fn ready(&self) -> bool {
        self.present || self.saved
    }
}

impl IonHome {
    pub fn validate_api_key_login(&self, provider: &str) -> Result<(), ConfigError> {
        let cfg = self.load()?;
        // A provider-scoped key applies to every route with that provider ID.
        for route in cfg
            .active
            .iter()
            .chain(&cfg.routes)
            .filter(|r| r.provider == provider)
        {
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
        Ok((env.is_some() || saved).then(|| Credential {
            env: env.unwrap_or_default().into(),
            present: env.and_then(key).is_some(),
            saved,
        }))
    }

    pub fn resolve_endpoint(&self, route: &Route) -> Result<Endpoint, ConfigError> {
        let mut ep = route.endpoint()?;
        if route.provider != CODEX_PROVIDER_ID {
            let env = route.credential_env();
            ep.api_key = match env.and_then(key) {
                Some(key) => Some(key),
                None => self.saved_key(&route.provider)?,
            };
            if let Some(env) = env.filter(|_| ep.api_key.is_none()) {
                return Err(ConfigError::Credential(env.into()));
            }
        }
        ep.validate()?;
        Ok(ep)
    }

    fn saved_key(&self, provider: &str) -> Result<Option<String>, ConfigError> {
        Ok(AuthStore::new(self.clone()).api_key(provider)?)
    }
}

fn key(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.trim().is_empty())
}
