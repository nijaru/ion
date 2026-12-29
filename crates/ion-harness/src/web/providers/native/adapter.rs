//! Only the active connection's provider and wire can authorize native search.
use super::{Plan, Request};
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

    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "openai-codex",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::DeepSeek => "deepseek",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "OpenAI Codex",
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::DeepSeek => "DeepSeek",
            Self::OpenRouter => "OpenRouter",
        }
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
