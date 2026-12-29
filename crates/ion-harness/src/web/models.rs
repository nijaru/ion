//! Search authority comes from accepted connections, never from a model name
//! or from finding an API key in the environment.
use super::providers::native::ADAPTERS;
use crate::{
    auth::{AuthStatus, AuthStore, OAuthEndpoints, codex_endpoint_override},
    config::{
        Config, Credentials, IonHome, Route, SearchProvider as Provider, SearchRoute,
        SearchSettings, default_model,
    },
};
use ion_ai::{WireFormat, http::Endpoint};
use serde_json::{Value, json};
use std::collections::HashMap;
use url::Url;

/// The accepted credential source, never the secret or an inferred default
/// variable. The saved API key and keyless routes each have one slot per provider.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Account {
    Provider(Provider),
    Environment(String),
    Codex(String),
}

#[derive(Clone)]
enum Auth {
    Api {
        env: Option<String>,
    },
    Codex {
        account: String,
        oauth: OAuthEndpoints,
    },
}

/// A non-secret description of the connection selected alongside the model.
#[derive(Clone)]
pub struct SearchTarget {
    pub(super) route: Route,
    pub(super) base: Url,
    auth: Option<Auth>,
}

impl SearchTarget {
    pub fn unavailable(route: &Route) -> Option<Self> {
        route.validate().ok()?;
        Some(Self {
            route: route.clone(),
            base: Url::parse(&route.endpoint).ok()?,
            auth: None,
        })
    }

    pub(crate) fn bound(
        route: &Route,
        ep: &Endpoint,
        env: Option<&str>,
        codex: Option<(String, OAuthEndpoints)>,
    ) -> Option<Self> {
        let mut target = Self::unavailable(route)?;
        target.base = ep.base_url.clone();
        target.auth = if route.wire == WireFormat::CodexResponses {
            codex.map(|(account, oauth)| Auth::Codex { account, oauth })
        } else {
            ep.api_key
                .as_deref()
                .filter(|key| target.accepts(key))
                .map(|_| Auth::Api {
                    env: env.map(str::to_owned),
                })
        };
        Some(target)
    }

    fn accepts(&self, key: &str) -> bool {
        !key.trim().is_empty()
            && key.is_ascii()
            && !key.bytes().any(|b| b.is_ascii_control())
            && !(self.route.wire == WireFormat::Anthropic && key.trim().starts_with("sk-ant-oat"))
    }

    fn explicit(home: &IonHome, route: &Route, credentials: Credentials) -> Option<Self> {
        let Ok((mut ep, env)) = home.bind_endpoint(route, credentials) else {
            return Self::unavailable(route);
        };
        let mut codex = None;
        if ep.wire == WireFormat::CodexResponses {
            match codex_endpoint_override() {
                Ok(Some(url)) => ep.base_url = url,
                Ok(None) => (),
                Err(_) => return Self::unavailable(route),
            }
            if let AuthStatus::Ready { account_id, .. } | AuthStatus::RefreshDue { account_id, .. } =
                AuthStore::new(home.clone()).status()
                && let Ok(oauth) = OAuthEndpoints::from_env()
            {
                codex = Some((account_id, oauth));
            }
        }
        Self::bound(route, &ep, env, codex)
    }

    pub(super) fn matches(&self, active: &ion_ai::ModelRef) -> bool {
        active.provider.0 == self.route.provider && active.model.0 == self.route.model
    }

    pub(super) fn codex_loopback(&self) -> bool {
        self.route.wire == WireFormat::CodexResponses && self.base.scheme() == "http"
    }

    pub(super) fn account(&self, product: Provider) -> Account {
        match &self.auth {
            Some(Auth::Api { env: Some(name) }) => Account::Environment(name.clone()),
            Some(Auth::Codex { account, .. }) => Account::Codex(account.clone()),
            _ => Account::Provider(product),
        }
    }

    pub(super) fn identity(&self) -> Value {
        // The same configured variable may resolve to an environment key or
        // fall back to the saved slot. Only the first aliases a direct grant.
        let account = match &self.auth {
            Some(Auth::Api { env }) => env.as_deref(),
            Some(Auth::Codex { account, .. }) => Some(account.as_str()),
            None => None,
        };
        json!([
            self.route.provider,
            self.route.wire,
            self.base.as_str(),
            self.route.model,
            self.route.credential_env(),
            account
        ])
    }

    // Never retain a bearer in a frozen catalog. Recheck the credential source
    // (and Codex account under its refresh lock) immediately before dispatch.
    pub(super) async fn credential(
        &self,
        home: &IonHome,
    ) -> Result<(String, Option<String>), &'static str> {
        match &self.auth {
            None => Err("missing credential"),
            Some(Auth::Api { env }) => {
                let (ep, source) = home
                    .bind_endpoint(&self.route, Credentials::Current)
                    .map_err(|_| "missing credential")?;
                if source != env.as_deref() {
                    return Err("credential source changed; use /reload");
                }
                ep.api_key
                    .filter(|key| self.accepts(key))
                    .map(|key| (key, None))
                    .ok_or("missing credential")
            }
            Some(Auth::Codex { account, oauth }) => {
                let token = AuthStore::new(home.clone())
                    .ensure_fresh(None, Some(account), oauth)
                    .await
                    .map_err(|_| "Codex authentication unavailable; use /login")?;
                Ok((token.access_token, Some(token.account_id)))
            }
        }
    }
}

#[derive(Clone, Default)]
enum Active {
    #[default]
    None,
    Unsupported(String),
    Bound(Provider),
}

#[derive(Clone, Default)]
pub struct SearchModels {
    home: Option<IonHome>,
    active: Active,
    targets: HashMap<Provider, SearchTarget>,
}

impl SearchModels {
    pub fn new(home: &IonHome, cfg: &Config, active: Option<SearchTarget>) -> Self {
        Self::bind(home, cfg, active, |_| true)
    }

    fn bind(
        home: &IonHome,
        cfg: &Config,
        active: Option<SearchTarget>,
        include: impl Fn(Provider) -> bool,
    ) -> Self {
        let mut models = Self {
            home: Some(home.clone()),
            ..Self::default()
        };
        if let Some(target) = active {
            models.active = match ADAPTERS.iter().find(|a| a.matches(&target.route)) {
                Some(adapter) => {
                    models.targets.insert(adapter.product, target);
                    Active::Bound(adapter.product)
                }
                None => Active::Unsupported(target.route.provider),
            };
        }
        // Explicit products can use another accepted model. Prefer the saved
        // connection over the catalog default, even when its key is missing.
        for adapter in ADAPTERS {
            let provider = adapter.product;
            if !adapter.is_model() || !include(provider) || models.targets.contains_key(&provider) {
                continue;
            }
            let id = adapter.provider;
            let route = cfg
                .routes()
                .find(|r| adapter.matches(r))
                .or_else(|| cfg.bound_route(id, default_model(id)?))
                .filter(|r| adapter.matches(r));
            if let Some(target) =
                route.and_then(|r| SearchTarget::explicit(home, &r, Credentials::Current))
            {
                models.targets.insert(provider, target);
            }
        }
        models
    }

    pub fn refresh(&mut self, id: &str, active: Option<SearchTarget>, credentials: Credentials) {
        let Some((&p, target)) = self.targets.iter().find(|(_, t)| t.route.provider == id) else {
            return;
        };
        let next = if self.active() == Some(p) {
            active
                .filter(|t| p.adapter().is_some_and(|a| a.matches(&t.route)))
                .or_else(|| SearchTarget::unavailable(&target.route))
        } else {
            self.home
                .as_ref()
                .and_then(|home| SearchTarget::explicit(home, &target.route, credentials))
        };
        if let Some(next) = next {
            self.targets.insert(p, next);
        }
    }

    pub(super) fn active(&self) -> Option<Provider> {
        match self.active {
            Active::Bound(p) => Some(p),
            _ => None,
        }
    }

    pub(super) fn unsupported(&self, active: Option<&ion_ai::ModelRef>) -> String {
        let provider = active
            .map(|m| m.provider.0.as_str())
            .or(match &self.active {
                Active::Unsupported(id) => Some(id),
                _ => None,
            });
        match provider {
            Some(id) => format!("{id} does not support native web search"),
            None => "unsupported active model".into(),
        }
    }

    pub(super) fn target(&self, p: Provider) -> Option<(&SearchTarget, &IonHome)> {
        Some((self.targets.get(&p)?, self.home.as_ref()?))
    }

    pub(super) fn status(&self, settings: SearchSettings) -> SearchStatus {
        SearchStatus {
            settings,
            active: self.active(),
            unsupported: self.active().is_none().then(|| self.unsupported(None)),
            targets: self
                .targets
                .iter()
                .map(|(&p, t)| {
                    let state = if t.auth.is_some() {
                        "available"
                    } else {
                        "missing credential"
                    };
                    let wire = json!(t.route.wire);
                    (
                        p,
                        TargetStatus {
                            state,
                            description: format!(
                                "{state} · {}/{} · {} · {}",
                                t.route.provider,
                                t.route.model,
                                wire.as_str().unwrap_or_default(),
                                t.base
                            ),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// Display-only snapshot. No credential values or account identifiers.
#[derive(Clone, Default)]
pub struct SearchStatus {
    pub settings: SearchSettings,
    pub active: Option<Provider>,
    unsupported: Option<String>,
    targets: HashMap<Provider, TargetStatus>,
}

#[derive(Clone)]
struct TargetStatus {
    state: &'static str,
    description: String,
}

impl SearchStatus {
    /// Inspect the saved selection without starting a session or refreshing tokens.
    pub fn configured(home: &IonHome, cfg: &Config) -> Self {
        // Unlike the picker, the report doesn't need credentials for products
        // outside the saved chain.
        let selected = |p| cfg.search.providers().iter().any(|r| r.provider() == p);
        let active = cfg
            .active()
            .filter(|route| {
                ADAPTERS.iter().any(|a| {
                    a.matches(route)
                        && (selected(Provider::Native) || (a.is_model() && selected(a.product)))
                })
            })
            .and_then(|route| SearchTarget::explicit(home, &route, Credentials::Current));
        let mut status = SearchModels::bind(home, cfg, active, selected).status(cfg.search.clone());
        if status.active.is_none() {
            status.unsupported = Some(
                match cfg.default_model.as_ref().or(cfg.last_model.as_ref()) {
                    Some(id) => format!("{} unsupported", id.split('/').next().unwrap_or_default()),
                    None => "no active model".into(),
                },
            );
        }
        status
    }

    pub fn resolved(&self, route: &SearchRoute) -> Option<Provider> {
        match route.provider() {
            Provider::Native => self.active,
            p => Some(p),
        }
    }

    pub fn availability(&self, route: &SearchRoute) -> &str {
        let Some(p) = self.resolved(route) else {
            return self.unsupported();
        };
        if route.provider() != Provider::Native && !p.is_model() {
            return route.availability();
        }
        self.targets
            .get(&p)
            .map_or("no compatible model", |t| t.state)
    }

    pub fn chain(&self) -> String {
        self.settings
            .providers()
            .iter()
            .map(|route| {
                let state = self.availability(route);
                match (route.provider(), self.active, state) {
                    (Provider::Native, None, _) => format!("Native ({state})"),
                    (Provider::Native, Some(p), "available") => format!("Native ({})", p.label()),
                    (Provider::Native, Some(p), _) => format!("Native ({} · {state})", p.label()),
                    (_, _, "available" | "credential set") => route.label(),
                    _ => format!("{} ({state})", route.label()),
                }
            })
            .collect::<Vec<_>>()
            .join(" → ")
    }

    fn unsupported(&self) -> &str {
        self.unsupported
            .as_deref()
            .unwrap_or("unsupported active model")
    }

    pub fn describe(&self, p: Provider) -> Option<&str> {
        if p == Provider::Native && self.active.is_none() {
            return Some(self.unsupported());
        }
        // A direct route uses its own configured key, even when native can
        // reach the same product with the active model's credentials.
        if p != Provider::Native && !p.is_model() {
            return None;
        }
        let p = if p == Provider::Native {
            self.active?
        } else {
            p
        };
        self.targets
            .get(&p)
            .map(|target| target.description.as_str())
            .or_else(|| p.is_model().then_some("no compatible model"))
    }
}
