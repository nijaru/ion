//! Native search follows the accepted model connection, not the saved catalog.
use super::providers::native::Adapter;
use crate::{
    auth::{AuthStore, OAuthEndpoints},
    config::{Credentials, IonHome, Route, SearchProvider, SearchRoute, SearchSettings},
};
use ion_ai::{WireFormat, http::Endpoint};
use serde::Serialize;
use serde_json::{Value, json};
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
    Active(Box<SearchTarget>, IonHome),
}

impl SearchModels {
    pub fn new(home: &IonHome, active: Option<SearchTarget>) -> Self {
        match active {
            Some(target) => Self::Active(Box::new(target), home.clone()),
            None => Self::Unbound,
        }
    }
    pub(crate) fn configured(home: &IonHome, cfg: &crate::config::Config) -> Self {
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
            .and_then(|route| {
                Adapter::resolve(&route)
                    .and_then(|_| crate::routes::ModelBinding::current(home, &route).ok())
                    .and_then(|b| b.search)
                    .or_else(|| SearchTarget::unavailable(&route))
            });
        Self::new(home, active)
    }
    pub fn refresh(&mut self, active: Option<SearchTarget>) {
        if let Self::Active(target, _) = self {
            if let Some(next) = active {
                **target = next;
            } else {
                target.auth = None;
            }
        }
    }
    pub(super) fn native(&self) -> Option<(Adapter, &SearchTarget, &IonHome)> {
        let Self::Active(target, home) = self else {
            return None;
        };
        target.auth.as_ref()?;
        Some((Adapter::resolve(&target.route)?, target, home))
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
            let Self::Active(target, _) = self else {
                entry.status = "no active model".into();
                return entry;
            };
            let Some(adapter) = Adapter::resolve(&target.route) else {
                entry.status = format!("{} unsupported", target.route.provider);
                return entry;
            };
            entry.provider = Some(adapter.id());
            entry.label = format!("Native ({})", adapter.label());
            entry.billing = if adapter == Adapter::Codex {
                "subscription"
            } else {
                "metered"
            };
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
