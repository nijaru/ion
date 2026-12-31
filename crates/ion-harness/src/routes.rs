//! Model identities and provider bindings shared by coding clients.

mod acp;
pub use acp::{AcpCatalog, AcpRoute};

use std::{io, sync::Arc};

use ion_agent::{ModelProvider, ResolvedModel, StreamFuture, SubagentModelInfo, SubagentRoutes};
use ion_ai::{Effort, HttpProvider, ModelId, ModelRef, ProviderId, Request, WireError, WireFormat};

use crate::{
    auth::{AuthStore, CodexProvider, OAuthEndpoints, codex_endpoint_override},
    config::{Config, ConfigError, Credentials, IonHome, Route},
};

pub type ModelRoute = (Arc<dyn ModelProvider>, ModelRef);

pub fn model_ref(route: &Route) -> ModelRef {
    ModelRef {
        provider: ProviderId(route.provider.clone()),
        model: ModelId(route.model.clone()),
    }
}

/// The client, identity and credential notice describe the same accepted
/// connection. Resolution never searches for another route or provider.
pub struct ModelBinding {
    pub client: ModelRoute,
    pub search: Option<crate::SearchTarget>,
    pub fast: bool,
    pub env: Option<String>,
}

pub fn bind(home: &IonHome, route: &Route) -> Result<ModelRoute, ConfigError> {
    Ok(ModelBinding::current(home, route)?.client)
}

impl ModelBinding {
    pub fn current(home: &IonHome, route: &Route) -> Result<Self, ConfigError> {
        Self::resolve(home, route, None, Credentials::Current)
    }

    pub fn unavailable(model: Option<ModelRef>) -> Self {
        Self {
            client: unavailable_route(model),
            fast: false,
            env: None,
            search: None,
        }
    }

    pub fn resolve(
        home: &IonHome,
        route: &Route,
        fast: Option<bool>,
        credentials: Credentials,
    ) -> Result<Self, ConfigError> {
        let fast = fast.unwrap_or_else(|| route.default_fast());
        if fast && !route.supports_priority() {
            return Err(ConfigError::FastUnavailable);
        }
        let (mut ep, env) = home.bind_endpoint(route, credentials)?;
        let model = model_ref(route);
        let efforts = route.efforts();
        let search;
        let provider: Arc<dyn ModelProvider> = if ep.wire == WireFormat::CodexResponses {
            if let Some(url) = codex_endpoint_override()? {
                ep.base_url = url;
            }
            let oauth = OAuthEndpoints::from_env()?;
            let provider =
                CodexProvider::new(AuthStore::new(home.clone()), oauth.clone(), ep.clone())?
                    .with_efforts(model.model.0.clone(), efforts)
                    .with_priority(fast);
            search = crate::SearchTarget::bound(
                route,
                &ep,
                env,
                Some((provider.account_id().to_owned(), oauth)),
            );
            Arc::new(provider)
        } else {
            search = crate::SearchTarget::bound(route, &ep, env, None);
            Arc::new(
                HttpProvider::new(ep)?
                    .with_credential_env(env)
                    .with_efforts(model.model.0.clone(), efforts),
            )
        };
        Ok(Self {
            client: (provider, model),
            search,
            fast,
            env: env.map(str::to_owned),
        })
    }
}

/// A live session already chose its effort, including leaving it to the provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EffortChoice {
    #[default]
    Saved,
    Exact(Option<Effort>),
}

impl EffortChoice {
    pub fn from_override(level: Option<Effort>) -> Self {
        level.map_or(Self::Saved, |level| Self::Exact(Some(level)))
    }

    /// Only the dedicated remove-default action erases a saved preference.
    pub fn remembered(self, saved: Option<Effort>) -> Option<Effort> {
        match self {
            Self::Exact(Some(level)) => Some(level),
            _ => saved,
        }
    }
}

/// Route capabilities and effective settings shared by headless and interactive clients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelMeta {
    pub context_window: Option<u64>,
    pub pricing: Option<crate::config::Pricing>,
    /// Saved preference, including values no longer offered by this model.
    pub default_effort: Option<Effort>,
    pub efforts: ion_ai::EffortSet,
    /// None if this model has no speed tiers.
    pub default_fast: Option<bool>,
    pub fast: bool,
}

impl Default for ModelMeta {
    fn default() -> Self {
        Self::native(None)
    }
}

impl ModelMeta {
    /// Only native models without a known route use the generic effort set.
    /// An unprobed ACP peer instead supplies an empty set of confirmed levels.
    pub fn native(route: Option<&Route>) -> Self {
        let default_fast = route.filter(|r| r.supports_priority()).map(|r| r.fast);
        Self {
            context_window: route.and_then(Route::effective_context_window),
            pricing: route.and_then(Route::effective_pricing),
            default_effort: route.and_then(|r| r.default_effort),
            efforts: route.map_or_else(
                || {
                    std::iter::once(Effort::Off)
                        .chain(Effort::STANDARD.iter().copied())
                        .collect()
                },
                Route::efforts,
            ),
            default_fast,
            fast: default_fast.unwrap_or(false),
        }
    }

    pub fn resolve_effort(
        self,
        backend: &ion_agent::ExecutionBackend,
        choice: EffortChoice,
    ) -> Result<Option<Effort>, String> {
        let EffortChoice::Exact(effort) = choice else {
            return Ok(self.effective_default());
        };
        // ACP choices are suggestions until the peer selects the model and
        // returns its current options. Don't reject an explicit level on cache data.
        if matches!(backend, ion_agent::ExecutionBackend::Agent(_)) {
            return Ok(effort);
        }
        check_effort(self.efforts, effort).map_err(|err| err.to_string())?;
        Ok(effort)
    }

    pub fn effective_default(self) -> Option<Effort> {
        self.default_effort
            .filter(|saved| self.efforts.contains(*saved))
    }
}

pub fn check_effort(levels: ion_ai::EffortSet, effort: Option<Effort>) -> io::Result<()> {
    if let Some(level) = effort
        && !levels.contains(level)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Thinking level {} is unsupported by this model",
                level.label()
            ),
        ));
    }
    Ok(())
}

/// Resolve an exact binding without fuzzy matching or inferring a connection.
pub fn qualified_route(cfg: &Config, provider: &str, model: &str) -> io::Result<Route> {
    if provider.is_empty() || model.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "model route must be PROVIDER/MODEL",
        ));
    }
    cfg.bound_route(provider, model).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown route {provider}/{model}; configure it with ion use"),
        )
    })
}

/// Frozen selection policy for delegated work and separate summarizers.
/// Credentials are resolved anew when binding a client.
pub struct ConfiguredRoutes {
    pub home: IonHome,
    pub cfg: Arc<Config>,
    pub active: ModelRef,
    pub window: Option<u64>,
    pub max_output: Option<u32>,
    pub allow_unavailable: bool,
}

impl SubagentRoutes for ConfiguredRoutes {
    fn list(&self) -> Vec<SubagentModelInfo> {
        // Only saved bindings, never catalog guesses, discovered endpoints or credentials.
        self.cfg
            .routes()
            .map(|route| SubagentModelInfo {
                id: format!("{}/{}", route.provider, route.model),
                efforts: route.efforts().levels().collect(),
                default_effort: route.supported_default_effort(),
                active: model_ref(&route) == self.active,
            })
            .collect()
    }

    fn resolve(&self, spec: &str) -> Result<ResolvedModel, String> {
        // Background requests must never fall through to a different provider's raw ID.
        let (provider, model) = spec
            .split_once('/')
            .filter(|(p, m)| !p.is_empty() && !m.is_empty())
            .ok_or("model route must be PROVIDER/MODEL")?;
        let route = match qualified_route(&self.cfg, provider, model) {
            Ok(route) => route,
            Err(_) if self.allow_unavailable => {
                let (client, model) = unavailable_route(Some(ModelRef {
                    provider: ProviderId(provider.into()),
                    model: ModelId(model.into()),
                }));
                return Ok(ResolvedModel::new(client, model));
            }
            Err(err) => return Err(err.to_string()),
        };
        let (provider, model) = match bind(&self.home, &route) {
            Ok(client) => client,
            Err(_) if self.allow_unavailable => unavailable_route(Some(model_ref(&route))),
            Err(err) => return Err(err.to_string()),
        };
        Ok(ResolvedModel {
            provider,
            model,
            effort: route.supported_default_effort(),
            // A primary window override cannot enlarge a separate route.
            context_window: route
                .effective_context_window()
                .or(self.window)
                .or(self.cfg.compaction.context_window),
            max_output: self.max_output,
        })
    }
}

// Runtime profiles require a nonempty provider ID; this one cannot name a saved route.
pub const UNCONFIGURED_PROVIDER: &str = "@unconfigured";

struct UnconfiguredProvider;

impl ModelProvider for UnconfiguredProvider {
    fn available(&self) -> bool {
        false
    }

    fn stream(&self, _req: Arc<Request>) -> StreamFuture<'_> {
        Box::pin(std::future::ready(Err(WireError::Auth(
            "No model configured; run /providers".into(),
        ))))
    }
}

pub fn unavailable_route(model: Option<ModelRef>) -> ModelRoute {
    (
        Arc::new(UnconfiguredProvider),
        model.unwrap_or_else(|| ModelRef {
            provider: ProviderId(UNCONFIGURED_PROVIDER.into()),
            model: ModelId("no model".into()),
        }),
    )
}

pub fn is_unconfigured(model: &ModelRef) -> bool {
    model.provider.0.is_empty() || model.provider.0 == UNCONFIGURED_PROVIDER
}

/// Exact identities in the caller's catalog. Availability only matters after matching.
pub struct ModelQuery<'a> {
    pub provider: Option<&'a str>,
    pub name: &'a str,
    pub effort: Option<Effort>,
    pub matches: Vec<usize>,
}

impl<'a> ModelQuery<'a> {
    pub fn resolve<'b>(spec: &'a str, ids: impl Iterator<Item = &'b str> + Clone) -> Self {
        // A provider prefix reserves its namespace even if a proxy exposes the same ID.
        let provider = spec.split_once('/').map(|(p, _)| p).filter(|p| {
            ids.clone().any(|id| {
                id.split_once('/')
                    .is_some_and(|(provider, _)| provider.eq_ignore_ascii_case(p))
            })
        });
        let literal = |name: &str| {
            let mut found = Vec::new();
            for (i, id) in ids.clone().enumerate() {
                let candidate = if provider.is_some() {
                    if id == name {
                        return vec![i];
                    }
                    id
                } else if let Some((_, model)) = id.split_once('/') {
                    model
                } else {
                    continue;
                };
                if candidate.eq_ignore_ascii_case(name) {
                    found.push(i);
                }
            }
            found
        };
        let matches = literal(spec);
        if matches.is_empty()
            && let Some((name, suffix)) = spec.rsplit_once(':')
            && !name.is_empty()
            && let Some(level) = Effort::levels().find(|e| e.label().eq_ignore_ascii_case(suffix))
        {
            return Self {
                provider,
                name,
                effort: Some(level),
                matches: literal(name),
            };
        }
        Self {
            provider,
            name: spec,
            effort: None,
            matches,
        }
    }
}

#[test]
fn saved_effort_never_overrides_an_explicit_provider_default() {
    let backend = ion_agent::ExecutionBackend::Model(unavailable_route(None).0);
    let mut meta = ModelMeta {
        default_effort: Some(Effort::High),
        efforts: [Effort::High].into_iter().collect(),
        ..Default::default()
    };
    let resolve = |meta: ModelMeta, choice| meta.resolve_effort(&backend, choice);
    assert_eq!(resolve(meta, EffortChoice::Saved), Ok(Some(Effort::High)));
    assert_eq!(resolve(meta, EffortChoice::Exact(None)), Ok(None));

    // A narrowed route retains the saved preference for editing, not execution.
    meta.efforts = [Effort::Low].into_iter().collect();
    assert_eq!(resolve(meta, EffortChoice::Saved), Ok(None));
    assert!(resolve(meta, EffortChoice::Exact(Some(Effort::High))).is_err());
    assert_eq!(
        EffortChoice::Exact(None).remembered(meta.default_effort),
        Some(Effort::High)
    );
}

#[test]
fn configured_routes_keep_exact_ids_and_route_limits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let mut route = Route::new("local", "vendor/model", "http://127.0.0.1:8000/v1");
    route.context_window = Some(8192);
    route.default_effort = Some(Effort::Low);
    let mut cfg = Config::default();
    cfg.select_route(route.clone());
    let mut routes = ConfiguredRoutes {
        home: IonHome::new(dir.path().to_owned()),
        cfg: Arc::new(cfg),
        active: model_ref(&route),
        window: Some(32768),
        max_output: Some(512),
        allow_unavailable: false,
    };
    let child = routes.resolve("local/vendor/model")?;
    assert_eq!(child.model, routes.active);
    assert_eq!(child.context_window, route.context_window);
    assert_eq!(child.max_output, routes.max_output);
    assert_eq!(child.effort, route.default_effort);
    assert!(routes.resolve("vendor/model").is_err());
    routes.allow_unavailable = true;
    let missing = routes.resolve("vendor/model")?;
    assert!(!missing.provider.available());
    assert_eq!(missing.model.provider.0, "vendor");
    assert_eq!(missing.model.model.0, "model");
    assert!(routes.resolve("model").is_err());
    Ok(())
}

#[test]
fn literal_identity_precedes_suffixes_and_availability() {
    let ids = [
        "local/Test",
        "local/test",
        "proxy/vendor/model:high",
        "proxy/vendor/model",
        "other/test",
    ];
    let resolve = |spec| ModelQuery::resolve(spec, ids.iter().copied());
    assert_eq!(resolve("test").matches, [0, 1, 4]);
    assert_eq!(resolve("local/Test").matches, [0]);
    assert_eq!(resolve("LOCAL/TEST").matches, [0, 1]);
    let literal = resolve("vendor/model:high");
    assert_eq!(literal.matches, [2]);
    assert_eq!(literal.effort, None);
    let shorthand = resolve("vendor/model:high:off");
    assert_eq!(shorthand.matches, [2]);
    assert_eq!(shorthand.effort, Some(Effort::Off));
}
