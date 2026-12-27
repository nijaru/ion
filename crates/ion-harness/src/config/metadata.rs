use ion_ai::{Effort, http::WireFormat};

use crate::auth::CODEX_PROVIDER_ID;

use super::{Pricing, Provider, Route};

mod catalog;

/// Reviewed offline metadata, not a list of account entitlements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogModel {
    pub id: &'static str,
    pub context_window: u64,
    pub release_date: Option<&'static str>,
    pub priority: bool,
}

impl CatalogModel {
    const fn with_priority(mut self) -> Self {
        self.priority = true;
        self
    }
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
        priority: false,
    }
}

pub fn catalog_models(provider: &str) -> &'static [CatalogModel] {
    match provider {
        CODEX_PROVIDER_ID => catalog::OPENAI_CODEX,
        "anthropic" => catalog::ANTHROPIC,
        "openai" => catalog::OPENAI,
        "google" => catalog::GOOGLE,
        "deepseek" => catalog::DEEPSEEK,
        "openrouter" => catalog::OPENROUTER,
        "xiaomi" => catalog::XIAOMI,
        "meta" => catalog::META,
        _ => &[],
    }
}

pub fn default_model(provider: &str) -> Option<&'static str> {
    Some(match provider {
        CODEX_PROVIDER_ID => "gpt-6.2-sol",
        "anthropic" => "claude-opus-4-8",
        "openai" => "gpt-5.5",
        "google" => "gemini-3.1-pro-preview",
        "deepseek" => "deepseek-flash",
        "openrouter" => "moonshotai/kimi-k2.7-code",
        "xiaomi" => "mimo-v2.6-pro",
        "meta" => "muse-ember-1.1",
        _ => return None,
    })
}

fn supports_max(model: &str, codex: bool) -> bool {
    matches!(
        model,
        "gpt-5.6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-6-astra"
            | "gpt-6-luna"
            | "gpt-6-sol"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.3-astra"
    ) || (!codex
        && matches!(
            model,
            "gpt-5.6-cyber"
                | "gpt-6-cyber"
                | "gpt-daybreak-blue-latest"
                | "gpt-daybreak-red-latest"
                | "gpt-6-astra-healthcare"
                | "gpt-6-luna-healthcare"
                | "gpt-6.1-sol-healthcare"
                | "gpt-6.1-terra-healthcare"
                | "gpt-6.2-astra-healthcare"
                | "gpt-6.2-sol-healthcare"
                | "gpt-6.3-astra-healthcare"
        ))
}

impl Route {
    pub fn supports_priority(&self) -> bool {
        self.wire == WireFormat::CodexResponses
            && self.provider == CODEX_PROVIDER_ID
            && catalog::OPENAI_CODEX
                .iter()
                .any(|m| m.id == self.model && m.priority)
    }

    /// Wire capabilities before applying user preferences, excluding Off.
    pub fn supported_efforts(&self) -> &'static [Effort] {
        let codex = self.wire == WireFormat::CodexResponses;
        if (codex
            || (self.wire == WireFormat::Responses
                && matches!(self.cloud_model(), Some(("openai", _)))))
            && supports_max(&self.model, codex)
        {
            return &Effort::ALL[1..];
        }
        if codex {
            return &Effort::STANDARD[1..];
        }
        if self.wire == WireFormat::Anthropic {
            return ion_ai::codec::anthropic::supported_efforts(&self.model);
        }
        if self.wire == WireFormat::Gemini {
            return ion_ai::codec::gemini::supported_efforts(&self.model);
        }
        if self.wire == WireFormat::ChatCompletions
            && let Some(levels) = self.chat_completions_efforts()
        {
            return levels;
        }
        match self.cloud_model() {
            Some(("openai", m)) if family(m, "gpt-5.5-pro") => &Effort::STANDARD[2..],
            Some(("openai", m)) if family(m, "gpt-5.6") => &Effort::STANDARD[1..],
            Some(("openai", m))
                if family(m, "gpt-5.4") || family(m, "gpt-5.5") || m.starts_with("gpt-6") =>
            {
                &Effort::STANDARD[1..]
            }
            Some(("openai", m)) if family(m, "gpt-5-mini") || family(m, "gpt-5-nano") => {
                &Effort::STANDARD[..4]
            }
            Some(("openai", m)) if family(m, "o3") || family(m, "o4-mini") => {
                &Effort::STANDARD[1..4]
            }
            _ => Effort::STANDARD,
        }
    }

    /// Explicit choices in the picker and at runtime, including Off if permitted.
    pub fn efforts(&self) -> ion_ai::EffortSet {
        Effort::levels()
            .filter(|&level| self.supports_effort(level))
            .collect()
    }

    pub fn supports_effort(&self, level: Effort) -> bool {
        if self
            .enabled_efforts
            .as_ref()
            .is_some_and(|levels| !levels.contains(&level))
        {
            return false;
        }
        if level == Effort::Off {
            return match self.wire {
                WireFormat::Gemini => ion_ai::codec::gemini::supports_off(&self.model),
                WireFormat::Responses if self.provider == "meta" => false,
                WireFormat::Responses | WireFormat::CodexResponses => {
                    ion_ai::codec::responses::supports_off(&self.model)
                }
                WireFormat::ChatCompletions => self.chat_completions_off_supported(),
                WireFormat::Anthropic => ion_ai::codec::anthropic::supports_off(&self.model),
            };
        }
        self.supported_efforts().contains(&level)
    }

    pub fn default_fast(&self) -> bool {
        self.fast && self.supports_priority()
    }

    pub fn supported_default_effort(&self) -> Option<Effort> {
        self.default_effort.filter(|&e| self.supports_effort(e))
    }

    fn chat_completions_efforts(&self) -> Option<&'static [Effort]> {
        use ion_ai::codec::chat::Reasoning;
        match self
            .chat_reasoning
            .unwrap_or_else(|| Reasoning::for_provider(&self.provider))
        {
            Reasoning::Xiaomi => return Some(&[Effort::High]),
            Reasoning::DeepSeek if self.model == "deepseek-v4-pro" => {
                return Some(&[Effort::High, Effort::Max]);
            }
            Reasoning::DeepSeek => return Some(&[Effort::Low, Effort::High, Effort::Max]),
            _ => {}
        }
        let (provider, model) = self.cloud_model()?;
        match (provider, model) {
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
        if self.context_window == Some(0) || self.reported_context_window == Some(0) {
            return None;
        }
        self.context_window
            .or(self.reported_context_window)
            .or_else(|| {
                let (p, m) = self.cloud_model()?;
                catalog_models(p)
                    .iter()
                    .find_map(|entry| (entry.id == m).then_some(entry.context_window))
                    .or_else(|| match p {
                        "anthropic" if m.starts_with("claude-") => Some(200_000),
                        "google" if family(m, "gemini-4") => None,
                        "openai" if family(m, "gpt-6.3-astra") => None,
                        "google" if m.starts_with("gemini-") => Some(1_048_576),
                        "openai" if m.starts_with("gpt-5") || m.starts_with("gpt-6") => {
                            Some(400_000)
                        }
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
                "anthropic" if matches!(m, "claude-opus-5-5" | "claude-opus-5-6") => {
                    (4.0, 20.0, 0.20, 5.0)
                }
                "anthropic" if matches!(m, "claude-sonnet-5-5" | "claude-sonnet-5-6") => {
                    (2.0, 10.0, 0.10, 2.50)
                }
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
                "google" if matches!(m, "gemini-4-hydrogen" | "gemini-helium") => {
                    (1.5, 7.5, 0.075, 0.0)
                }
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
                "openrouter" => catalog::openrouter_rates(m)?,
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
    assert!(
        !Provider::find("google")
            .unwrap()
            .route("gemini-4-neon")
            .supports_effort(Effort::Off)
    );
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
        (
            "gemini-4-hydrogen",
            (1.5, 7.5, 0.075),
            &Effort::STANDARD[1..],
        ),
        ("gemini-helium", (1.5, 7.5, 0.075), Effort::STANDARD),
        (
            "models/gemini-4-neon",
            (3.0, 15.0, 0.15),
            &Effort::STANDARD[1..],
        ),
    ] {
        let mut route = Provider::find("google").unwrap().route(model);
        let price = route.effective_pricing().unwrap();
        assert_eq!((price.input, price.output, price.cache_read), rates);
        assert_eq!(route.effective_context_window(), Some(1_048_576));
        assert_eq!(route.supported_efforts(), levels);
        route.wire = WireFormat::ChatCompletions;
        assert_eq!(route.supported_efforts(), Effort::STANDARD);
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
fn xiaomi_thinking_is_binary_even_through_a_proxy() {
    let mut route = Provider::find("xiaomi").unwrap().route("mimo-v2.6-pro");
    route.endpoint = "https://proxy.invalid/v1".into();
    route.default_effort = Some(Effort::Low);
    assert_eq!(route.supported_efforts(), &[Effort::High]);
    assert!(route.supports_effort(Effort::Off));
    assert!(!route.supports_effort(Effort::Low));
    assert_eq!(route.supported_default_effort(), None);
}

#[cfg(test)]
#[test]
fn reasoning_levels_match_the_route_not_the_global_picker() {
    for (provider, model) in [("openai", "gpt-5.5"), (CODEX_PROVIDER_ID, "gpt-6.2-sol")] {
        let mut route = Provider::find(provider).unwrap().route(model);
        route.default_effort = Some(Effort::Minimal);
        assert_eq!(
            route.supported_efforts(),
            if provider == CODEX_PROVIDER_ID {
                &Effort::ALL[1..]
            } else {
                &Effort::STANDARD[1..]
            }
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
    for model in ["claude-opus-4-6", "claude-sonnet-4-6"] {
        let route = anthropic.route(model);
        assert!(route.supports_effort(Effort::Max));
        assert!(!route.supports_effort(Effort::XHigh));
    }
    for model in [
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-fable-5",
        "claude-fable-5-1",
    ] {
        let route = anthropic.route(model);
        assert_eq!(route.supported_efforts(), &Effort::ALL[1..]);
        assert!(!route.supports_effort(Effort::Off));
    }
    let openai = Provider::find("openai").unwrap();
    for model in [
        "o3",
        "gpt-5-mini",
        "gpt-5.3-codex",
        "gpt-6-astra",
        "gpt-6.3-astra",
    ] {
        assert!(!openai.route(model).supports_effort(Effort::Off), "{model}");
    }
    assert!(openai.route("gpt-5.6-sol").supports_effort(Effort::Max));
    let mini = openai.route("gpt-5-mini");
    assert!(mini.supported_efforts().contains(&Effort::Minimal));
    assert!(!mini.supported_efforts().contains(&Effort::XHigh));
}
