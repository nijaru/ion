use ion_wire::{Effort, http::WireFormat};

use crate::auth::CODEX_PROVIDER_ID;

use super::{Pricing, Provider, Route};

// Reviewed models.dev v2 metadata, not a list of account entitlements.
// The first entry for each provider is its default, independent of release order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogModel {
    pub id: &'static str,
    pub context_window: u64,
    pub release_date: Option<&'static str>,
}

const fn model(
    id: &'static str,
    context_window: u64,
    release_date: Option<&'static str>,
) -> CatalogModel {
    CatalogModel {
        id,
        context_window,
        release_date,
    }
}

const CODEX: &[CatalogModel] = &[
    model("gpt-6.2-sol", 500_000, Some("2026-11-17")),
    model("gpt-6.2-astra", 272_000, Some("2026-11-17")),
    model("gpt-6.3-astra", 272_000, Some("2026-12-11")),
    model("gpt-6.1-sol", 500_000, Some("2026-09-29")),
    model("gpt-6.1-terra", 500_000, Some("2026-10-26")),
    model("gpt-6-sol", 272_000, Some("2026-09-22")),
    model("gpt-6-astra", 272_000, Some("2026-09-04")),
    model("gpt-6-luna", 272_000, Some("2026-09-22")),
    model("gpt-5.6-sol", 272_000, Some("2026-07-09")),
    model("gpt-5.6-luna", 272_000, Some("2026-07-09")),
    model("gpt-5.6-terra", 272_000, Some("2026-07-09")),
];

const ANTHROPIC: &[CatalogModel] = &[
    model("claude-opus-4-8", 1_000_000, Some("2026-05-28")),
    model("claude-sonnet-4-6", 1_000_000, Some("2026-02-17")),
    model("claude-haiku-4-5", 200_000, Some("2025-10-15")),
    model("claude-fable-5-2", 1_000_000, Some("2026-11-09")),
    model("claude-opus-5-5", 1_000_000, Some("2026-09-22")),
    model("claude-sonnet-5-5", 1_000_000, Some("2026-09-28")),
    model("claude-haiku-5-5", 1_000_000, Some("2026-10-07")),
];

const OPENAI: &[CatalogModel] = &[
    model("gpt-5.5", 400_000, Some("2026-04-23")),
    model("gpt-5.4", 400_000, Some("2026-03-05")),
    model("gpt-5-mini", 400_000, None),
    model("o3", 200_000, None),
    model("o4-mini", 200_000, None),
    model("gpt-6.3-astra", 272_000, Some("2026-12-11")),
    model("gpt-6.2-sol", 272_000, Some("2026-11-17")),
    model("gpt-6.2-astra", 272_000, Some("2026-11-17")),
    model("gpt-6.1-sol", 272_000, Some("2026-09-29")),
    model("gpt-6.1-terra", 272_000, Some("2026-10-26")),
    model("gpt-6-sol", 272_000, Some("2026-09-22")),
    model("gpt-6-astra", 272_000, Some("2026-09-04")),
    model("gpt-6-luna", 272_000, Some("2026-09-22")),
    model("gpt-5.6-sol", 272_000, Some("2026-07-09")),
    model("gpt-5.6-terra", 272_000, Some("2026-07-09")),
    model("gpt-5.6-luna", 272_000, Some("2026-07-09")),
];

const GOOGLE: &[CatalogModel] = &[
    model("gemini-3.1-pro-preview", 1_048_576, Some("2026-02-19")),
    model("gemini-3-flash-preview", 1_048_576, Some("2025-12-17")),
    model("gemini-2.5-pro", 1_048_576, Some("2025-06-17")),
    model("gemini-2.5-flash", 1_048_576, Some("2025-06-17")),
    model("gemini-4-argon", 1_048_576, Some("2026-10-13")),
    model("gemini-4-carbon", 1_048_576, Some("2026-11-10")),
    model("gemini-4-hydrogen", 1_048_576, Some("2026-11-12")),
    model("gemini-4-neon", 1_048_576, Some("2026-11-18")),
    model("gemini-3.8-flash", 1_048_576, Some("2026-09-02")),
];

const DEEPSEEK: &[CatalogModel] = &[
    model("deepseek-flash", 1_000_000, Some("2026-12-14")),
    model("deepseek-v4-pro", 1_000_000, Some("2026-08-13")),
];

const OPENROUTER: &[CatalogModel] = &[
    model("moonshotai/kimi-k2.7-code", 262_144, Some("2026-06-12")),
    model(
        "deepseek/deepseek-v4.1-flash",
        1_048_576,
        Some("2026-09-10"),
    ),
    model("deepseek/deepseek-v4-pro", 1_048_576, Some("2026-04-24")),
    model("deepseek/deepseek-v4-flash", 1_048_576, Some("2026-04-24")),
    model("deepseek/deepseek-chat", 163_840, Some("2025-12-01")),
    model("openai/gpt-5.4", 1_050_000, Some("2026-03-05")),
    model("openai/gpt-5.5", 1_050_000, Some("2026-04-23")),
    model("openai/gpt-5.5-pro", 1_050_000, Some("2026-04-23")),
    model("openai/gpt-5.6-terra", 1_050_000, Some("2026-07-09")),
    model("openai/gpt-6.2-sol", 1_050_000, Some("2026-11-17")),
    model("google/gemini-4-neon", 1_048_576, Some("2026-11-18")),
    model("google/gemini-3.8-flash", 1_048_576, Some("2026-09-02")),
    model("z-ai/glm-5.3", 1_048_576, Some("2026-08-14")),
    model("z-ai/glm-4.5v", 65_536, Some("2025-08-11")),
    model("xiaomi/mimo-v2.6-pro", 1_048_576, Some("2026-09-22")),
    model("meta/muse-spark-1.3", 1_048_576, Some("2026-09-02")),
    model(
        "mistralai/mistral-small-3.2-24b-instruct",
        131_072,
        Some("2025-06-20"),
    ),
];

const XIAOMI: &[CatalogModel] = &[
    model("mimo-v2.6-pro", 1_048_576, Some("2026-09-22")),
    model("mimo-v2.6-pro-ultraspeed", 1_048_576, Some("2026-09-22")),
    model("mimo-v2.6-flash", 1_048_576, Some("2026-09-22")),
];

const META: &[CatalogModel] = &[
    model("muse-ember-1.1", 1_048_576, Some("2026-12-08")),
    model("muse-spark-1.3", 1_048_576, Some("2026-09-02")),
];

pub fn catalog_models(provider: &str) -> &'static [CatalogModel] {
    match provider {
        CODEX_PROVIDER_ID => CODEX,
        "anthropic" => ANTHROPIC,
        "openai" => OPENAI,
        "google" => GOOGLE,
        "deepseek" => DEEPSEEK,
        "openrouter" => OPENROUTER,
        "xiaomi" => XIAOMI,
        "meta" => META,
        _ => &[],
    }
}

pub fn default_model(provider: &str) -> Option<&'static str> {
    catalog_models(provider).first().map(|m| m.id)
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
        if self.wire == WireFormat::ChatCompletions
            && let Some(levels) = self.chat_completions_efforts()
        {
            return levels;
        }
        match self.cloud_model() {
            Some(("openai", m)) if family(m, "gpt-5.5-pro") => &Effort::ALL[2..],
            Some(("openai", m)) if family(m, "gpt-5.6") => &Effort::ALL[1..],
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
                WireFormat::Responses if self.provider == "meta" => false,
                WireFormat::Responses | WireFormat::CodexResponses => {
                    !ion_wire::codec::responses::requires_reasoning(&self.model)
                }
                WireFormat::ChatCompletions => self.chat_completions_off_supported(),
                WireFormat::Anthropic => !matches!(
                    self.cloud_model(),
                    Some((
                        "anthropic",
                        "claude-fable-5-2" | "claude-opus-5-5" | "claude-sonnet-5-5"
                    ))
                ),
            };
        }
        self.supported_efforts().contains(&level)
    }

    pub fn supported_default_effort(&self) -> Option<Effort> {
        self.default_effort.filter(|&e| self.supports_effort(e))
    }

    fn chat_completions_efforts(&self) -> Option<&'static [Effort]> {
        let (provider, model) = self.cloud_model()?;
        match (provider, model) {
            ("deepseek", "deepseek-flash") => Some(&[Effort::Low, Effort::High]),
            ("xiaomi", "mimo-v2.6-pro" | "mimo-v2.6-pro-ultraspeed" | "mimo-v2.6-flash") => {
                Some(&[Effort::High])
            }
            ("deepseek", "deepseek-v4-pro") => Some(&[Effort::High]),
            ("openrouter", "moonshotai/kimi-k2.7-code") => {
                Some(&[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High])
            }
            ("openrouter", "deepseek/deepseek-v4.1-flash") => Some(&[Effort::Low, Effort::High]),
            ("openrouter", "deepseek/deepseek-v4-pro")
            | ("openrouter", "deepseek/deepseek-v4-flash") => Some(&[Effort::High, Effort::XHigh]),
            ("openrouter", "deepseek/deepseek-chat")
            | ("openrouter", "mistralai/mistral-small-3.2-24b-instruct") => Some(&[]),
            ("openrouter", "openai/gpt-5.4")
            | ("openrouter", "openai/gpt-5.5")
            | ("openrouter", "openai/gpt-5.6-terra") => {
                Some(&[Effort::Low, Effort::Medium, Effort::High, Effort::XHigh])
            }
            ("openrouter", "openai/gpt-5.5-pro") => {
                Some(&[Effort::Medium, Effort::High, Effort::XHigh])
            }
            ("openrouter", "openai/gpt-6.2-sol") | ("openrouter", "google/gemini-4-neon") => {
                Some(&[Effort::Low, Effort::Medium, Effort::High, Effort::XHigh])
            }
            ("openrouter", "google/gemini-3.8-flash") => {
                Some(&[Effort::Low, Effort::Medium, Effort::High])
            }
            ("openrouter", "z-ai/glm-5.3") => Some(&[Effort::Low, Effort::High]),
            ("openrouter", "z-ai/glm-4.5v") | ("openrouter", "xiaomi/mimo-v2.6-pro") => {
                Some(&[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High])
            }
            _ => None,
        }
    }

    fn chat_completions_off_supported(&self) -> bool {
        match self.cloud_model() {
            Some(("openrouter", model)) => !matches!(
                model,
                "moonshotai/kimi-k2.7-code"
                    | "openai/gpt-5.5-pro"
                    | "openai/gpt-6.2-sol"
                    | "google/gemini-4-neon"
                    | "google/gemini-3.8-flash"
                    | "z-ai/glm-5.3"
                    | "meta/muse-spark-1.3"
            ),
            _ => true,
        }
    }

    pub fn effective_context_window(&self) -> Option<u64> {
        self.context_window.or_else(|| {
            let (p, m) = self.cloud_model()?;
            catalog_models(p)
                .iter()
                .find_map(|entry| (entry.id == m).then_some(entry.context_window))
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
                "anthropic" if m == "claude-fable-5-2" => (8.0, 40.0, 0.20, 10.0),
                "anthropic" if m == "claude-opus-5-5" => (4.0, 20.0, 0.20, 5.0),
                "anthropic" if m == "claude-sonnet-5-5" => (2.0, 10.0, 0.10, 2.50),
                "anthropic" if m == "claude-haiku-5-5" => (0.10, 0.50, 0.01, 0.125),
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
                "google" if m == "gemini-3.8-flash" => (0.75, 3.75, 0.075, 0.0),
                "openai" if m == "gpt-6.3-astra" => (8.0, 40.0, 0.40, 10.0),
                // Pinned Pi keeps newer OpenAI prices ahead of models.dev lag.
                "openai" if matches!(m, "gpt-6.2-sol" | "gpt-6.1-sol") => (2.0, 10.0, 0.10, 2.50),
                "openai" if m == "gpt-6.2-astra" => (8.0, 40.0, 0.40, 10.0),
                "openai" if m == "gpt-6.1-terra" => (1.0, 5.0, 0.05, 1.25),
                "openai" if m == "gpt-6-sol" => (2.0, 10.0, 0.20, 2.50),
                "openai" if m == "gpt-6-astra" => (10.0, 50.0, 1.0, 12.50),
                "openai" if m == "gpt-6-luna" => (0.10, 0.50, 0.01, 0.125),
                "openai" if m == "gpt-5.6-sol" => (4.0, 20.0, 0.40, 5.0),
                "openai" if m == "gpt-5.6-terra" => (2.0, 12.0, 0.20, 2.50),
                "openai" if m == "gpt-5.6-luna" => (0.20, 1.20, 0.02, 0.25),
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
                "meta" if m == "muse-ember-1.1" => (0.07, 0.35, 0.002, 0.0),
                "meta" if m == "muse-spark-1.3" => (1.25, 4.25, 0.15, 0.0),
                "xiaomi" if m == "mimo-v2.6-pro" => (0.435, 0.87, 0.0036, 0.0),
                "xiaomi" if m == "mimo-v2.6-pro-ultraspeed" => (4.35, 8.7, 0.036, 0.0),
                "xiaomi" if m == "mimo-v2.6-flash" => (0.14, 0.28, 0.0028, 0.0),
                "deepseek" if m == "deepseek-flash" => (0.30, 1.20, 0.006, 0.0),
                "deepseek" if m == "deepseek-v4-pro" => (1.32, 3.96, 0.044, 0.0),
                "openrouter" if m == "moonshotai/kimi-k2.7-code" => (0.63, 3.50, 0.15, 0.0),
                "openrouter" if m == "deepseek/deepseek-v4.1-flash" => (0.05, 0.48, 0.018, 0.0),
                "openrouter" if m == "deepseek/deepseek-v4-pro" => (0.50207, 1.5862, 0.23, 0.0),
                "openrouter" if m == "deepseek/deepseek-v4-flash" => (0.09, 0.18, 0.018, 0.0),
                "openrouter" if m == "deepseek/deepseek-chat" => (0.32, 0.89, 0.0, 0.0),
                "openrouter" if m == "openai/gpt-5.4" => (2.50, 15.0, 0.25, 0.0),
                "openrouter" if m == "openai/gpt-5.5" => (5.0, 30.0, 0.50, 0.0),
                "openrouter" if m == "openai/gpt-5.5-pro" => (30.0, 180.0, 0.0, 0.0),
                "openrouter" if m == "openai/gpt-5.6-terra" => (2.0, 12.0, 0.20, 2.50),
                "openrouter" if m == "openai/gpt-6.2-sol" => (2.0, 10.0, 0.10, 2.50),
                "openrouter" if m == "google/gemini-4-neon" => (3.0, 15.0, 0.15, 0.083333),
                "openrouter" if m == "google/gemini-3.8-flash" => (0.825, 4.125, 0.0825, 0.041667),
                "openrouter" if m == "z-ai/glm-5.3" => (0.0697, 1.40, 0.0689, 0.0),
                "openrouter" if m == "z-ai/glm-4.5v" => (0.60, 1.80, 0.11, 0.0),
                "openrouter" if m == "xiaomi/mimo-v2.6-pro" => (0.435, 0.87, 0.0036, 0.0),
                "openrouter" if m == "meta/muse-spark-1.3" => (1.25, 4.25, 0.15, 0.0),
                "openrouter" if m == "mistralai/mistral-small-3.2-24b-instruct" => {
                    (0.075, 0.20, 0.0, 0.0)
                }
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
        ("gemini-3.8-flash", (0.75, 3.75, 0.075), &Effort::ALL[1..4]),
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
    assert_eq!(
        anthropic.route("claude-haiku-4-5").supported_efforts(),
        &Effort::ALL[..4]
    );
    assert!(
        anthropic
            .route("claude-3-haiku")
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
