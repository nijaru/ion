//! Match accepted connections by provider and wire, never by model name.
use super::{Plan, Provider, Request};
use crate::{config::Route, web::providers::deepseek};
use ion_ai::WireFormat;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::web) enum Adapter {
    Codex,
    OpenAi,
    Anthropic,
    Gemini,
    DeepSeek,
    OpenRouter,
}

impl Adapter {
    // Explicit DeepSeek uses the standalone API with its own environment key.
    pub const MODELS: [Self; 5] = [
        Self::Codex,
        Self::OpenAi,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
    ];

    pub fn product(self) -> Provider {
        match self {
            Self::Codex => Provider::Codex,
            Self::OpenAi => Provider::OpenAi,
            Self::Anthropic => Provider::Anthropic,
            Self::Gemini => Provider::Gemini,
            Self::DeepSeek => Provider::DeepSeek,
            Self::OpenRouter => Provider::OpenRouter,
        }
    }

    pub fn provider(self) -> &'static str {
        match self {
            Self::Gemini => "google",
            _ => self.product().id(),
        }
    }

    pub fn model(product: Provider) -> Option<Self> {
        Self::MODELS.into_iter().find(|a| a.product() == product)
    }

    pub fn resolve(route: &Route) -> Option<Self> {
        Some(match (route.provider.as_str(), route.wire) {
            ("openai-codex", WireFormat::CodexResponses) => Self::Codex,
            ("openai", WireFormat::Responses) => Self::OpenAi,
            ("anthropic", WireFormat::Anthropic) => Self::Anthropic,
            ("google", WireFormat::Gemini) => Self::Gemini,
            ("deepseek", WireFormat::ChatCompletions) => Self::DeepSeek,
            ("openrouter", WireFormat::ChatCompletions) => Self::OpenRouter,
            _ => return None,
        })
    }

    pub fn plan(self, r: &Request) -> Result<Plan, &'static str> {
        if r.date_range.any() {
            return Err("cannot filter dates");
        }
        match self {
            Self::DeepSeek => return deepseek::plan(r),
            Self::Gemini | Self::OpenRouter if r.has_domains() => {
                return Err("cannot filter domains");
            }
            Self::Anthropic if !r.domains.include.is_empty() && !r.domains.exclude.is_empty() => {
                return Err("cannot combine include and exclude domains");
            }
            _ => (),
        }
        Ok(Plan::Model(self))
    }
}
