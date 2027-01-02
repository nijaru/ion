//! Native search follows the accepted model connection, not the saved catalog.
use super::providers::{Account, native::Adapter};
use crate::{
    auth::{AuthStore, OAuthEndpoints},
    config::{
        Config, Credentials, IonHome, Route, SearchProvider, SearchRoute, SearchSettings,
        default_model,
    },
    routes::ModelBinding,
};
use ion_ai::{WireFormat, http::Endpoint};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use url::Url;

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

    fn resolve(home: &IonHome, route: &Route, credentials: Credentials) -> Option<Self> {
        Adapter::resolve(route)
            .and_then(|_| ModelBinding::resolve(home, route, None, credentials).ok())
            .and_then(|binding| binding.search)
            .or_else(|| Self::unavailable(route))
    }

    pub(super) fn account(&self, adapter: Adapter) -> Option<Account> {
        Some(match self.auth.as_ref()? {
            Auth::Api { env: Some(name) } => Account::Environment(name.clone()),
            Auth::Api { env: None } => Account::Saved(adapter.product()),
            Auth::Codex { account, .. } => Account::Codex(account.clone()),
        })
    }

    pub(super) fn matches(&self, active: &ion_ai::ModelRef) -> bool {
        active.provider.0 == self.route.provider && active.model.0 == self.route.model
    }

    pub(super) fn codex_loopback(&self) -> bool {
        self.route.wire == WireFormat::CodexResponses && self.base.scheme() == "http"
    }

    pub(super) fn identity(&self) -> Value {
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

    // Recheck the accepted source (and Codex account under its refresh lock)
    // before dispatch. A logout must not reveal another saved account.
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
pub enum SearchModels {
    #[default]
    Unbound,
    Peer,
    Local {
        home: IonHome,
        active: Option<Arc<SearchTarget>>,
        explicit: HashMap<SearchProvider, Arc<SearchTarget>>,
    },
}

impl SearchModels {
    pub fn new(home: &IonHome, cfg: &Config, active: Option<SearchTarget>) -> Self {
        // Freeze picker candidates from the accepted configuration. Never skip
        // a matching connection just because its credential is missing.
        let active = active.map(Arc::new);
        let mut explicit = HashMap::new();
        for adapter in Adapter::MODELS {
            // Keep the fallback even while the active connection shadows it.
            // Leaving that model must not require consulting disk again.
            let provider = adapter.provider();
            let route = cfg
                .routes()
                .find(|r| Adapter::resolve(r) == Some(adapter))
                .or_else(|| cfg.bound_route(provider, default_model(provider)?))
                .filter(|r| Adapter::resolve(r) == Some(adapter));
            let Some(route) = route else { continue };
            if let Some(target) = active.as_ref().filter(|t| t.route == route) {
                explicit.insert(adapter.product(), target.clone());
            } else if let Some(target) = SearchTarget::resolve(home, &route, Credentials::Current) {
                explicit.insert(adapter.product(), Arc::new(target));
            }
        }
        Self::Local {
            home: home.clone(),
            active,
            explicit,
        }
    }
    /// An in-place model change updates native search, not the session's
    /// independently accepted provider bindings. Peers have no local catalog.
    pub fn with_active(&self, target: Option<SearchTarget>) -> Option<Self> {
        let Self::Local { home, explicit, .. } = self else {
            return None;
        };
        Some(Self::Local {
            home: home.clone(),
            active: target.map(Arc::new),
            explicit: explicit.clone(),
        })
    }

    pub(crate) fn configured(home: &IonHome, cfg: &Config) -> Self {
        let id = cfg
            .default_model
            .as_deref()
            .or(cfg.last_model.as_deref())
            .and_then(|id| id.split_once('/'));
        if id.is_some_and(|(provider, _)| cfg.acp.iter().any(|p| p.id == provider)) {
            return Self::Peer;
        }
        let active = id
            .and_then(|(p, m)| cfg.bound_route(p, m))
            .and_then(|route| SearchTarget::resolve(home, &route, Credentials::Current));
        Self::new(home, cfg, active)
    }
    pub fn refresh(
        &mut self,
        provider: &str,
        next: Option<SearchTarget>,
        credentials: Credentials,
    ) -> bool {
        let Self::Local {
            home,
            active,
            explicit,
        } = self
        else {
            return false;
        };
        let mut changed = false;
        if let Some(target) = active
            && target.route.provider == provider
        {
            if let Some(next) = next {
                *target = Arc::new(next);
            } else {
                Arc::make_mut(target).auth = None;
            }
            changed = true;
        }
        for target in explicit
            .values_mut()
            .filter(|t| t.route.provider == provider)
        {
            if let Some(next) = SearchTarget::resolve(home, &target.route, credentials) {
                *target = Arc::new(next);
                changed = true;
            }
        }
        changed
    }
    pub(super) fn connection(
        &self,
        id: SearchProvider,
    ) -> Option<(Adapter, &Arc<SearchTarget>, &IonHome)> {
        let Self::Local {
            home,
            active,
            explicit,
        } = self
        else {
            return None;
        };
        if id == SearchProvider::Native {
            let target = active.as_ref()?;
            return Some((Adapter::resolve(&target.route)?, target, home));
        }
        let adapter = Adapter::model(id)?;
        // A matching active connection takes precedence even if its
        // credentials are unavailable. Never silently try a sibling account.
        let target = active
            .iter()
            .chain(explicit.get(&id))
            .find(|t| Adapter::resolve(&t.route) == Some(adapter))?;
        Some((adapter, target, home))
    }
    pub(super) fn describe(&self, route: &SearchRoute, ready: bool) -> RouteStatus {
        let p = route.provider();
        let mut entry = RouteStatus {
            provider: Some(p.id()),
            label: route.label(),
            billing: p.billing(),
            status: if ready { "ready" } else { "missing credential" }.into(),
        };
        if p == SearchProvider::Native {
            entry.provider = None;
            let Self::Local {
                active: Some(target),
                ..
            } = self
            else {
                entry.status = "no active model".into();
                return entry;
            };
            let Some(adapter) = Adapter::resolve(&target.route) else {
                entry.status = format!("{} unsupported", target.route.provider);
                return entry;
            };
            let product = adapter.product();
            entry.provider = Some(product.id());
            entry.label = format!("Native ({})", product.label());
            entry.billing = product.billing();
        }
        entry
    }
}

#[derive(Clone, Serialize)]
pub struct RouteStatus {
    pub provider: Option<&'static str>,
    pub label: String,
    pub status: String,
    pub billing: &'static str,
}

/// Display-only snapshot of the same frozen bindings used for installation.
#[derive(Clone, Serialize)]
pub struct SearchStatus {
    #[serde(skip)]
    pub settings: SearchSettings,
    pub selected: bool,
    pub installed: bool,
    pub state: String,
    pub routes: Vec<RouteStatus>,
    #[serde(skip)]
    pub(super) options: Vec<(SearchRoute, RouteStatus)>,
}
impl SearchStatus {
    pub fn options(&self) -> &[(SearchRoute, RouteStatus)] {
        &self.options
    }
    pub fn chain(&self) -> String {
        self.routes
            .iter()
            .map(|r| {
                if r.status == "ready" {
                    r.label.clone()
                } else {
                    format!("{} ({})", r.label, r.status)
                }
            })
            .collect::<Vec<_>>()
            .join(" → ")
    }
}
impl Default for SearchStatus {
    fn default() -> Self {
        super::WebTools::default().status(Default::default())
    }
}
