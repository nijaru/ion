use ion_wire::{Effort, http::WireFormat};

use crate::auth::CODEX_PROVIDER_ID;

use super::{Pricing, Provider, Route};

pub const CODEX_MODELS: &[(&str, u64)] = &[
    ("gpt-6.2-sol", 500_000),
    ("gpt-6.2-astra", 272_000),
    ("gpt-6.3-astra", 272_000),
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
    ("gpt-6.3-astra", 272_000),
];

const GOOGLE_MODELS: &[(&str, u64)] = &[
    ("gemini-3.1-pro-preview", 1_048_576),
    ("gemini-3-flash-preview", 1_048_576),
    ("gemini-2.5-pro", 1_048_576),
    ("gemini-2.5-flash", 1_048_576),
    ("gemini-4-argon", 1_048_576),
    ("gemini-4-carbon", 1_048_576),
    ("gemini-4-hydrogen", 1_048_576),
    ("gemini-4-neon", 1_048_576),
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
            return &Effort::ALL[1..];
        }
        if self.wire == WireFormat::Anthropic {
            return ion_wire::codec::anthropic::supported_efforts(&self.model);
        }
        if self.wire == WireFormat::Gemini {
            return ion_wire::codec::gemini::supported_efforts(&self.model);
        }
        match self.cloud_model() {
            Some(("openai", m)) if family(m, "gpt-5.5-pro") => &Effort::ALL[2..],
            Some(("openai", m))
                if family(m, "gpt-5.4") || family(m, "gpt-5.5") || m.starts_with("gpt-6") =>
            {
                &Effort::ALL[1..]
            }
            Some(("openai", m)) if family(m, "gpt-5-mini") || family(m, "gpt-5-nano") => {
                &Effort::ALL[..4]
            }
            Some(("openai", m)) if family(m, "o3") || family(m, "o4-mini") => &Effort::ALL[1..4],
            _ => Effort::ALL,
        }
    }

    pub fn supports_effort(&self, level: Effort) -> bool {
        if level == Effort::Off {
            return match self.wire {
                WireFormat::Gemini => !self.model.contains("2.5-pro"),
                WireFormat::Responses | WireFormat::CodexResponses => {
                    !ion_wire::codec::responses::requires_reasoning(&self.model)
                }
                _ => true,
            };
        }
        self.supported_efforts().contains(&level)
    }

    pub fn supported_default_effort(&self) -> Option<Effort> {
        self.default_effort.filter(|&e| self.supports_effort(e))
    }

    pub fn effective_context_window(&self) -> Option<u64> {
        self.context_window.or_else(|| {
            let (p, m) = self.cloud_model()?;
            catalog_models(p)
                .iter()
                .find_map(|&(id, n)| (id == m).then_some(n))
                .or_else(|| match p {
                    "anthropic" if m.starts_with("claude-") => Some(200_000),
                    "google" if family(m, "gemini-4") => None,
                    "openai" if family(m, "gpt-6.3-astra") => None,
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
                "google" if matches!(m, "gemini-4-argon" | "gemini-4-carbon") => {
                    (4.0, 20.0, 0.20, 0.0)
                }
                "google" if m == "gemini-4-hydrogen" => (1.5, 7.5, 0.075, 0.0),
                "google" if m == "gemini-4-neon" => (3.0, 15.0, 0.15, 0.0),
                "openai" if m == "gpt-6.3-astra" => (8.0, 40.0, 0.40, 10.0),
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
        (self.wire == p.wire && self.endpoint == p.endpoint).then_some((p.id, model))
    }
}

fn family(model: &str, id: &str) -> bool {
    model == id || model.strip_prefix(id).is_some_and(|s| s.starts_with('-'))
}

#[test]
fn responses_models_that_require_reasoning_reject_off() {
    for provider in ["openai", CODEX_PROVIDER_ID] {
        let p = Provider::find(provider).unwrap();
        assert!(p.route("gpt-6.1-terra").supports_effort(Effort::Off));
        for model in ["gpt-6.1-sol", "gpt-6.2-astra", "gpt-6.2-sol"] {
            assert!(!p.route(model).supports_effort(Effort::Off));
        }
    }
}

#[test]
fn gemini_pro_requires_thinking() {
    let google = Provider::find("google").unwrap();
    let route = google.route("models/gemini-2.5-pro");
    assert!(!route.supports_effort(Effort::Off));
    assert!(route.supports_effort(Effort::Minimal));
    assert!(
        google
            .route("gemini-2.5-flash")
            .supports_effort(Effort::Off)
    );
}

#[cfg(test)]
#[test]
fn catalog_rates_and_efforts_are_route_specific() {
    for (model, rates, levels) in [
        ("gemini-4-argon", (4.0, 20.0, 0.20), &Effort::ALL[1..4]),
        ("gemini-4-carbon", (4.0, 20.0, 0.20), &Effort::ALL[1..4]),
        ("gemini-4-hydrogen", (1.5, 7.5, 0.075), &Effort::ALL[1..]),
        ("models/gemini-4-neon", (3.0, 15.0, 0.15), &Effort::ALL[1..]),
    ] {
        let mut route = Provider::find("google").unwrap().route(model);
        let price = route.effective_pricing().unwrap();
        assert_eq!((price.input, price.output, price.cache_read), rates);
        assert_eq!(route.effective_context_window(), Some(1_048_576));
        assert_eq!(route.supported_efforts(), levels);
        route.wire = WireFormat::ChatCompletions;
        assert_eq!(route.supported_efforts(), Effort::ALL);
        assert_eq!(route.effective_pricing(), None);
        assert_eq!(route.effective_context_window(), None);
    }
    for provider in ["openai", CODEX_PROVIDER_ID] {
        let mut route = Provider::find(provider).unwrap().route("gpt-6.3-astra");
        assert_eq!(route.supported_efforts(), &Effort::ALL[1..]);
        assert_eq!(route.effective_context_window(), Some(272_000));
        assert_eq!(
            route.effective_pricing(),
            (provider == "openai").then_some(Pricing {
                input: 8.0,
                output: 40.0,
                cache_read: 0.4,
                cache_write: 10.0,
            })
        );
        route.endpoint = "https://compat.invalid/v1".into();
        assert_eq!(route.effective_pricing(), None);
        assert_eq!(route.effective_context_window(), None);
    }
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
    let anthropic = Provider::find("anthropic").unwrap();
    assert!(
        anthropic
            .route("claude-haiku-4-5")
            .supported_efforts()
            .is_empty()
    );
    assert_eq!(
        anthropic.route("claude-opus-4-8").supported_efforts(),
        &Effort::ALL[1..]
    );
    let mini = Provider::find("openai").unwrap().route("gpt-5-mini");
    assert!(mini.supported_efforts().contains(&Effort::Minimal));
    assert!(!mini.supported_efforts().contains(&Effort::XHigh));
}
