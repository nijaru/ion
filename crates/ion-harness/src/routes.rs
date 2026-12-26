//! Model identities and provider bindings shared by coding clients.

use std::sync::Arc;

use ion_agent::{ModelProvider, StreamFuture};
use ion_ai::{Effort, ModelId, ModelRef, ProviderId, Request, WireError};

pub type ModelRoute = (Arc<dyn ModelProvider>, ModelRef);

// Runtime profiles require a nonempty provider ID; this one cannot name a saved route.
pub const UNCONFIGURED_PROVIDER: &str = "@unconfigured";

struct UnconfiguredProvider;

impl ModelProvider for UnconfiguredProvider {
    fn available(&self) -> bool {
        false
    }

    fn stream(&self, _req: Request) -> StreamFuture<'_> {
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
            && let Some(level) = std::iter::once(Effort::Off)
                .chain(Effort::ALL.iter().copied())
                .find(|e| e.label().eq_ignore_ascii_case(suffix))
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
