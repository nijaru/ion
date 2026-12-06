use ion_wire::{Effort, http::WireFormat};

use crate::auth::CODEX_PROVIDER_ID;

const EFFORTS: &[Effort] = &[
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::XHigh,
];

use super::{Pricing, Provider, Route};

pub const CODEX_MODELS: &[(&str, u64)] = &[
    ("gpt-6.2-sol", 500_000),
    ("gpt-6.2-astra", 272_000),
    ("gpt-6.1-sol", 500_000),
    ("gpt-6.1-terra", 500_000),
    ("gpt-6-sol", 272_000),
    ("gpt-6-astra", 272_000),
    ("gpt-6-luna", 272_000),
    ("gpt-5.6-sol", 272_000),
    ("gpt-5.6-luna", 272_000),
    ("gpt-5.6-terra", 272_000),
];

const ANTHROPIC_MODELS: &[(&str, u64)] = &[
    ("claude-opus-4-8", 200_000),
    ("claude-sonnet-4-6", 200_000),
    ("claude-haiku-4-5", 200_000),
];

const OPENAI_MODELS: &[(&str, u64)] = &[
    ("gpt-5.5", 400_000),
    ("gpt-5.4", 400_000),
    ("gpt-5-mini", 400_000),
    ("o3", 200_000),
    ("o4-mini", 200_000),
];

const GOOGLE_MODELS: &[(&str, u64)] = &[
    ("gemini-3.1-pro-preview", 1_048_576),
    ("gemini-3-flash-preview", 1_048_576),
    ("gemini-2.5-pro", 1_048_576),
    ("gemini-2.5-flash", 1_048_576),
];

pub fn catalog_models(provider: &str) -> &'static [(&'static str, u64)] {
    match provider {
        CODEX_PROVIDER_ID => CODEX_MODELS,
        "anthropic" => ANTHROPIC_MODELS,
        "openai" => OPENAI_MODELS,
        "google" => GOOGLE_MODELS,
        _ => &[],
    }
}

pub fn default_model(provider: &str) -> Option<&'static str> {
    catalog_models(provider).first().map(|&(id, _)| id)
}

impl Route {
    pub fn supported_efforts(&self) -> &'static [Effort] {
        if self.wire == WireFormat::CodexResponses {
            return &EFFORTS[1..];
        }
        match self.cloud_model() {
            Some(("openai", m)) if family(m, "gpt-5.5-pro") => &EFFORTS[2..],
            Some(("openai", m)) if family(m, "gpt-5.5") || m.starts_with("gpt-6") => &EFFORTS[1..],
            Some(("openai", m)) if family(m, "gpt-5-mini") || family(m, "gpt-5-nano") => {
                &EFFORTS[..4]
            }
            Some(("openai", m)) if family(m, "o3") || family(m, "o4-mini") => &EFFORTS[1..4],
            _ => EFFORTS,
        }
    }

    pub fn supported_default_effort(&self) -> Option<Effort> {
        self.default_effort
            .filter(|e| self.supported_efforts().contains(e))
    }

    pub fn effective_context_window(&self) -> Option<u64> {
        self.context_window.or_else(|| {
            let (p, m) = self.cloud_model()?;
            catalog_models(p)
                .iter()
                .find_map(|&(id, n)| (id == m).then_some(n))
                .or_else(|| match p {
                    "anthropic" if m.starts_with("claude-") => Some(200_000),
                    "google" if m.starts_with("gemini-") => Some(1_048_576),
                    "openai" if m.starts_with("gpt-5") || m.starts_with("gpt-6") => Some(400_000),
                    "openai" if family(m, "o3") || family(m, "o4") => Some(200_000),
                    _ => None,
                })
        })
    }

    /// Built-in prices are estimates at standard (non-batch, short-context) rates.
    pub fn effective_pricing(&self) -> Option<Pricing> {
        if self.provider == CODEX_PROVIDER_ID {
            return None;
        }
        self.pricing.or_else(|| {
            let (p, m) = self.cloud_model()?;
            let (input, output, cache_read, cache_write) = match p {
                "anthropic" if m.starts_with("claude-sonnet-4") => (3.0, 15.0, 0.30, 3.75),
                "anthropic" if m.starts_with("claude-haiku-4") => (1.0, 5.0, 0.10, 1.25),
                "anthropic" if m.starts_with("claude-opus-4-") => {
                    if family(m, "claude-opus-4-0")
                        || family(m, "claude-opus-4-1")
                        || family(m, "claude-opus-4-20250514")
                    {
                        (15.0, 75.0, 1.50, 18.75)
                    } else {
                        (5.0, 25.0, 0.50, 6.25)
                    }
                }
                "google" if family(m, "gemini-2.5-flash-lite") => (0.10, 0.40, 0.01, 0.0),
                "google" if family(m, "gemini-2.5-flash") => (0.30, 2.50, 0.03, 0.0),
                "google" if family(m, "gemini-2.5-pro") => (1.25, 10.0, 0.125, 0.0),
                "google" if family(m, "gemini-3-flash") => (0.50, 3.0, 0.05, 0.0),
                "google" if family(m, "gemini-3-pro") || family(m, "gemini-3.1-pro") => {
                    (2.0, 12.0, 0.20, 0.0)
                }
                "openai" if family(m, "gpt-5-mini") => (0.25, 2.0, 0.025, 0.0),
                "openai" if family(m, "gpt-5-nano") => (0.05, 0.40, 0.005, 0.0),
                "openai" if family(m, "gpt-5.2-pro") => (21.0, 168.0, 0.0, 0.0),
                "openai" if family(m, "gpt-5-pro") => (15.0, 120.0, 0.0, 0.0),
                "openai" if family(m, "gpt-5.2") => (1.75, 14.0, 0.175, 0.0),
                "openai" if family(m, "gpt-5") || family(m, "gpt-5.1") => (1.25, 10.0, 0.125, 0.0),
                "openai" if family(m, "o3-pro") => (20.0, 80.0, 0.0, 0.0),
                "openai" if family(m, "o3-mini") || family(m, "o4-mini") => (1.10, 4.40, 0.55, 0.0),
                "openai" if family(m, "o3") => (2.0, 8.0, 0.50, 0.0),
                _ => return None,
            };
            Some(Pricing {
                input,
                output,
                cache_read,
                cache_write,
            })
        })
    }

    fn cloud_model(&self) -> Option<(&str, &str)> {
        let p = Provider::find(&self.provider)?;
        let model = self.model.as_str();
        let model = if p.id == "google" {
            model.strip_prefix("models/").unwrap_or(model)
        } else {
            model
        };
        (self.endpoint == p.endpoint).then_some((p.id, model))
    }
}

fn family(model: &str, id: &str) -> bool {
    model == id || model.strip_prefix(id).is_some_and(|s| s.starts_with('-'))
}

#[cfg(test)]
#[test]
fn reasoning_levels_match_the_route_not_the_global_picker() {
    for (provider, model) in [("openai", "gpt-5.5"), (CODEX_PROVIDER_ID, "gpt-6.2-sol")] {
        let mut route = Provider::find(provider).unwrap().route(model);
        route.default_effort = Some(Effort::Minimal);
        assert_eq!(
            route.supported_efforts(),
            [Effort::Low, Effort::Medium, Effort::High, Effort::XHigh]
        );
        assert_eq!(route.supported_default_effort(), None);
    }
    let mini = Provider::find("openai").unwrap().route("gpt-5-mini");
    assert!(mini.supported_efforts().contains(&Effort::Minimal));
    assert!(!mini.supported_efforts().contains(&Effort::XHigh));
}
