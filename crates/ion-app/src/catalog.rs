//! Curated starting points for the model wire APIs Ion currently implements.
//!
//! Each entry records a provider reference and when its metadata was checked.
//! A context window includes input and output tokens; it is not an independent
//! input allowance.
//! Catalog membership says the wire route exists, not that an account has access
//! to the model or that a live request has been qualified.
//! Claude 5 models emit signed thinking by default. The Messages route retains
//! their blocks and rebases changed prefixes; native live access still depends
//! on an Anthropic credential and account entitlement.

mod anthropic;
pub(crate) use anthropic::AdaptiveThinking;
pub use anthropic::AnthropicProfile;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogWire {
    OpenAiResponses(ResponsesProfile),
    DeepSeekChat,
    MiMoChat,
    OpenRouterChat,
    AnthropicMessages(AnthropicProfile),
    GeminiGenerateContent(GeminiProfile),
}

/// Verified OpenAI Responses effort and default-thinking behavior. An unknown
/// compatible endpoint model does not inherit capabilities from a name prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponsesProfile {
    XhighDefaultOff,
    Xhigh,
    Max,
    /// Reasoning cannot be disabled. Native OpenAI also places top-level
    /// instructions after the input, so use a leading developer message.
    Gpt62,
}

impl ResponsesProfile {
    pub(crate) fn for_model(id: &str) -> Option<Self> {
        match find("openai", id)?.wire {
            CatalogWire::OpenAiResponses(profile) => Some(profile),
            _ => None,
        }
    }
}

/// Verified upper thinking level for GenerateContent. Both profiles support
/// Low, Medium and High.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeminiProfile {
    High,
    XHigh,
}

impl GeminiProfile {
    pub(crate) fn for_model(id: &str) -> Option<Self> {
        match find("google", id)?.wire {
            CatalogWire::GeminiGenerateContent(profile) => Some(profile),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheLifetime {
    /// The route may cache, but Ion has no verified retention contract for it.
    Unknown,
    /// The provider manages retention and the exact lifetime is not a stable
    /// route contract Ion should assume.
    ProviderManaged,
    /// Verified minimum/default cache lifetimes for this model route.
    Fixed {
        default_seconds: u32,
        extended_seconds: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PromptCachePricing {
    /// Micro-US-dollars per million tokens.
    pub write_5m_microusd_per_million: u64,
    pub read_microusd_per_million: u64,
    pub output_microusd_per_million: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheRefresh {
    None,
    /// Replay the exact last request with a one-token output ceiling.
    ReplayOneToken,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PromptCacheCapabilities {
    /// Whether this route is expected to report cache read/write token detail.
    pub usage_details: bool,
    pub lifetime: PromptCacheLifetime,
    /// Whether the adapter must explicitly opt reusable requests into
    /// provider prompt caching.
    pub automatic_request: bool,
    /// Verified refresh mechanism for keeping the active prefix alive.
    pub refresh: PromptCacheRefresh,
    /// Current direct-route prices used only for economic warming decisions.
    pub pricing: Option<PromptCachePricing>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextMutationCapabilities {
    pub mid_conversation_system: bool,
    pub mid_conversation_tools: bool,
    pub inline_tool_definitions: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelCapabilities {
    pub prompt_cache: PromptCacheCapabilities,
    pub context_mutation: ContextMutationCapabilities,
}

impl ModelCapabilities {
    pub const fn conservative() -> Self {
        Self {
            prompt_cache: PromptCacheCapabilities {
                usage_details: false,
                lifetime: PromptCacheLifetime::Unknown,
                automatic_request: false,
                refresh: PromptCacheRefresh::None,
                pricing: None,
            },
            context_mutation: ContextMutationCapabilities {
                mid_conversation_system: false,
                mid_conversation_tools: false,
                inline_tool_definitions: false,
            },
        }
    }
}

const OPENAI_MANAGED_CACHE: ModelCapabilities = ModelCapabilities {
    prompt_cache: PromptCacheCapabilities {
        usage_details: true,
        lifetime: PromptCacheLifetime::ProviderManaged,
        automatic_request: false,
        refresh: PromptCacheRefresh::None,
        pricing: None,
    },
    context_mutation: ContextMutationCapabilities {
        mid_conversation_system: false,
        mid_conversation_tools: false,
        inline_tool_definitions: false,
    },
};

const OPENROUTER_PROVIDER_CACHE: ModelCapabilities = ModelCapabilities {
    prompt_cache: PromptCacheCapabilities {
        usage_details: true,
        lifetime: PromptCacheLifetime::ProviderManaged,
        automatic_request: false,
        refresh: PromptCacheRefresh::None,
        pricing: None,
    },
    context_mutation: ContextMutationCapabilities {
        mid_conversation_system: false,
        mid_conversation_tools: false,
        inline_tool_definitions: false,
    },
};

const ANTHROPIC_CACHE_ONLY: ModelCapabilities = ModelCapabilities {
    prompt_cache: PromptCacheCapabilities {
        usage_details: true,
        lifetime: PromptCacheLifetime::Fixed {
            default_seconds: 300,
            extended_seconds: Some(3600),
        },
        automatic_request: true,
        refresh: PromptCacheRefresh::ReplayOneToken,
        pricing: None,
    },
    context_mutation: ContextMutationCapabilities {
        mid_conversation_system: false,
        mid_conversation_tools: false,
        inline_tool_definitions: false,
    },
};

const fn anthropic_inline_context(pricing: Option<PromptCachePricing>) -> ModelCapabilities {
    ModelCapabilities {
        prompt_cache: PromptCacheCapabilities {
            usage_details: true,
            lifetime: PromptCacheLifetime::Fixed {
                default_seconds: 300,
                extended_seconds: Some(3600),
            },
            automatic_request: true,
            refresh: PromptCacheRefresh::ReplayOneToken,
            pricing,
        },
        context_mutation: ContextMutationCapabilities {
            mid_conversation_system: true,
            mid_conversation_tools: true,
            inline_tool_definitions: true,
        },
    }
}

const ANTHROPIC_OPUS_5_5: ModelCapabilities = anthropic_inline_context(Some(PromptCachePricing {
    write_5m_microusd_per_million: 5_000_000,
    read_microusd_per_million: 200_000,
    output_microusd_per_million: 20_000_000,
}));
const ANTHROPIC_SONNET_5_5: ModelCapabilities =
    anthropic_inline_context(Some(PromptCachePricing {
        write_5m_microusd_per_million: 2_500_000,
        read_microusd_per_million: 200_000,
        output_microusd_per_million: 10_000_000,
    }));
const ANTHROPIC_FABLE_5_1: ModelCapabilities = anthropic_inline_context(Some(PromptCachePricing {
    write_5m_microusd_per_million: 12_500_000,
    read_microusd_per_million: 250_000,
    output_microusd_per_million: 50_000_000,
}));
const ANTHROPIC_FABLE_5_2: ModelCapabilities = anthropic_inline_context(Some(PromptCachePricing {
    write_5m_microusd_per_million: 10_000_000,
    read_microusd_per_million: 200_000,
    output_microusd_per_million: 40_000_000,
}));
// Haiku 5.5 pricing changes with prompt size; don't infer an economic quote.
const ANTHROPIC_HAIKU_5_5: ModelCapabilities = anthropic_inline_context(None);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogModel {
    pub provider: &'static str,
    pub id: &'static str,
    pub label: &'static str,
    pub wire: CatalogWire,
    pub endpoint: &'static str,
    pub api_key_env: &'static str,
    /// Published total context window, including generated tokens.
    pub context_window: u32,
    /// Published maximum generated tokens for one request on this API.
    pub max_output_tokens: u32,
    /// Whether the current model page declares image input on this route.
    pub image_input: bool,
    pub capabilities: ModelCapabilities,
    pub source_url: &'static str,
    pub checked_on: &'static str,
}

const CHECKED_ON: &str = "2026-09-26";
const DIRECT_CHECKED_ON: &str = "2026-11-28";
const OPENAI_ENDPOINT: &str = "https://api.openai.com/v1/responses";
const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const CLAUDE_1M: (u32, u32) = (1_000_000, 128_000);
const OPENROUTER_ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
const DEEPSEEK_ENDPOINT: &str = "https://api.deepseek.com/chat/completions";
const MIMO_ENDPOINT: &str = "https://api.xiaomimimo.com/v1/chat/completions";

const fn openai_model(
    id: &'static str,
    label: &'static str,
    context_window: u32,
    profile: ResponsesProfile,
    source_url: &'static str,
) -> CatalogModel {
    CatalogModel {
        provider: "openai",
        id,
        label,
        wire: CatalogWire::OpenAiResponses(profile),
        endpoint: OPENAI_ENDPOINT,
        api_key_env: "OPENAI_API_KEY",
        context_window,
        max_output_tokens: 128_000,
        image_input: true,
        capabilities: OPENAI_MANAGED_CACHE,
        source_url,
        checked_on: DIRECT_CHECKED_ON,
    }
}

const fn anthropic_model(
    id: &'static str,
    label: &'static str,
    profile: AnthropicProfile,
    (context_window, max_output_tokens): (u32, u32),
    capabilities: ModelCapabilities,
    source_url: &'static str,
) -> CatalogModel {
    CatalogModel {
        provider: "anthropic",
        id,
        label,
        wire: CatalogWire::AnthropicMessages(profile),
        endpoint: ANTHROPIC_ENDPOINT,
        api_key_env: "ANTHROPIC_API_KEY",
        context_window,
        max_output_tokens,
        image_input: true,
        capabilities,
        source_url,
        checked_on: DIRECT_CHECKED_ON,
    }
}

const fn gemini_model(
    id: &'static str,
    label: &'static str,
    max_output_tokens: u32,
    profile: GeminiProfile,
    source_url: &'static str,
) -> CatalogModel {
    CatalogModel {
        provider: "google",
        id,
        label,
        wire: CatalogWire::GeminiGenerateContent(profile),
        endpoint: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: "GEMINI_API_KEY",
        context_window: 1_048_576,
        max_output_tokens,
        image_input: true,
        capabilities: ModelCapabilities::conservative(),
        source_url,
        checked_on: DIRECT_CHECKED_ON,
    }
}

const MODELS: &[CatalogModel] = &[
    CatalogModel {
        provider: "deepseek",
        id: "deepseek-flash",
        label: "DeepSeek V4.1 Flash",
        wire: CatalogWire::DeepSeekChat,
        endpoint: DEEPSEEK_ENDPOINT,
        api_key_env: "DEEPSEEK_API_KEY",
        context_window: 1_048_576,
        max_output_tokens: 384_000,
        image_input: true,
        capabilities: ModelCapabilities::conservative(),
        source_url: "https://api-docs.deepseek.com/quick_start/pricing/",
        checked_on: CHECKED_ON,
    },
    CatalogModel {
        provider: "xiaomi",
        id: "mimo-v2.6-flash",
        label: "MiMo V2.6 Flash",
        wire: CatalogWire::MiMoChat,
        endpoint: MIMO_ENDPOINT,
        api_key_env: "XIAOMI_API_KEY",
        context_window: 1_000_000,
        max_output_tokens: 131_072,
        image_input: true,
        capabilities: ModelCapabilities::conservative(),
        source_url: "https://mimo.mi.com/models/en-US/mimo-v2.6-flash",
        checked_on: CHECKED_ON,
    },
    CatalogModel {
        provider: "openrouter",
        id: "deepseek/deepseek-v4.1-flash",
        label: "DeepSeek V4.1 Flash via OpenRouter",
        wire: CatalogWire::OpenRouterChat,
        endpoint: OPENROUTER_ENDPOINT,
        api_key_env: "OPENROUTER_API_KEY",
        context_window: 1_048_576,
        max_output_tokens: 128_000,
        image_input: true,
        capabilities: OPENROUTER_PROVIDER_CACHE,
        source_url: "https://openrouter.ai/deepseek/deepseek-v4.1-flash/providers",
        checked_on: CHECKED_ON,
    },
    openai_model(
        "gpt-5.5",
        "GPT-5.5",
        1_050_000,
        ResponsesProfile::Xhigh,
        "https://developers.openai.com/api/docs/models/gpt-5.5",
    ),
    openai_model(
        "gpt-5.4-mini",
        "GPT-5.4 Mini",
        400_000,
        ResponsesProfile::XhighDefaultOff,
        "https://developers.openai.com/api/docs/models/gpt-5.4-mini",
    ),
    openai_model(
        "gpt-5.4",
        "GPT-5.4",
        1_050_000,
        ResponsesProfile::XhighDefaultOff,
        "https://developers.openai.com/api/docs/models/gpt-5.4",
    ),
    openai_model(
        "gpt-6.2-sol",
        "GPT-6.2 Sol",
        1_050_000,
        ResponsesProfile::Gpt62,
        "https://developers.openai.com/api/docs/models/gpt-6.2-sol",
    ),
    openai_model(
        "gpt-6.2-astra",
        "GPT-6.2 Astra",
        1_050_000,
        ResponsesProfile::Gpt62,
        "https://developers.openai.com/api/docs/models/gpt-6.2-astra",
    ),
    openai_model(
        "gpt-6.1-terra",
        "GPT-6.1 Terra",
        1_050_000,
        ResponsesProfile::Max,
        "https://developers.openai.com/api/docs/models/gpt-6.1-terra",
    ),
    openai_model(
        "gpt-6-luna",
        "GPT-6 Luna",
        1_050_000,
        ResponsesProfile::Max,
        "https://developers.openai.com/api/docs/models/gpt-6-luna",
    ),
    openai_model(
        "gpt-5.6-sol",
        "GPT-5.6 Sol",
        1_050_000,
        ResponsesProfile::Max,
        "https://developers.openai.com/api/docs/models/gpt-5.6-sol",
    ),
    CatalogModel {
        provider: "openrouter",
        id: "openai/gpt-5.4",
        label: "GPT-5.4 via OpenRouter",
        wire: CatalogWire::OpenRouterChat,
        endpoint: OPENROUTER_ENDPOINT,
        api_key_env: "OPENROUTER_API_KEY",
        context_window: 1_050_000,
        max_output_tokens: 128_000,
        image_input: true,
        capabilities: OPENROUTER_PROVIDER_CACHE,
        source_url: "https://openrouter.ai/openai/gpt-5.4",
        checked_on: CHECKED_ON,
    },
    anthropic_model(
        "claude-opus-5-5",
        "Claude Opus 5.5",
        AnthropicProfile::ALWAYS_ON_BOUND,
        CLAUDE_1M,
        ANTHROPIC_OPUS_5_5,
        "https://platform.claude.com/docs/en/models/opus-5-5/overview",
    ),
    anthropic_model(
        "claude-sonnet-5-5",
        "Claude Sonnet 5.5",
        AnthropicProfile::ALWAYS_ON_BOUND,
        CLAUDE_1M,
        ANTHROPIC_SONNET_5_5,
        "https://platform.claude.com/docs/en/models/sonnet-5-5/overview",
    ),
    anthropic_model(
        "claude-fable-5-1",
        "Claude Fable 5.1",
        AnthropicProfile::ALWAYS_ON_BOUND,
        CLAUDE_1M,
        ANTHROPIC_FABLE_5_1,
        "https://platform.claude.com/docs/en/models/fable-5-1/overview",
    ),
    anthropic_model(
        "claude-fable-5-2",
        "Claude Fable 5.2",
        AnthropicProfile::ALWAYS_ON_BOUND,
        CLAUDE_1M,
        ANTHROPIC_FABLE_5_2,
        "https://platform.claude.com/docs/en/models/fable-5-2/overview",
    ),
    anthropic_model(
        "claude-haiku-5-5",
        "Claude Haiku 5.5",
        AnthropicProfile::DEFAULT_ON_BOUND,
        CLAUDE_1M,
        ANTHROPIC_HAIKU_5_5,
        "https://platform.claude.com/docs/en/models/haiku-5-5/overview",
    ),
    anthropic_model(
        "claude-opus-4-6",
        "Claude Opus 4.6 (legacy)",
        AnthropicProfile::OPT_IN_MAX,
        CLAUDE_1M,
        ANTHROPIC_CACHE_ONLY,
        "https://platform.claude.com/docs/en/models/opus-4-6/overview",
    ),
    anthropic_model(
        "claude-sonnet-4-6",
        "Claude Sonnet 4.6 (legacy)",
        AnthropicProfile::OPT_IN_MAX,
        CLAUDE_1M,
        ANTHROPIC_CACHE_ONLY,
        "https://platform.claude.com/docs/en/models/sonnet-4-6/overview",
    ),
    anthropic_model(
        "claude-haiku-4-5-20251001",
        "Claude Haiku 4.5",
        AnthropicProfile::Budget,
        (200_000, 64_000),
        ANTHROPIC_CACHE_ONLY,
        "https://platform.claude.com/docs/en/models/haiku-4-5/overview",
    ),
    // Limits and effort tiers cross-checked against Pi 1.7.0's direct Google catalog.
    gemini_model(
        "gemini-4-neon",
        "Gemini 4 Neon",
        65_536,
        GeminiProfile::XHigh,
        "https://aistudio.google.com/docs/models/gemini-4-neon",
    ),
    gemini_model(
        "gemini-4-hydrogen",
        "Gemini 4 Hydrogen",
        65_536,
        GeminiProfile::XHigh,
        "https://aistudio.google.com/docs/models/gemini-4-hydrogen",
    ),
    gemini_model(
        "gemini-4-carbon",
        "Gemini 4 Carbon",
        32_768,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-4-carbon",
    ),
    gemini_model(
        "gemini-4-argon",
        "Gemini 4 Argon",
        32_768,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-4-argon",
    ),
    gemini_model(
        "gemini-3.8-flash",
        "Gemini 3.8 Flash",
        65_536,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-3.8-flash",
    ),
    gemini_model(
        "gemini-3.7-flash",
        "Gemini 3.7 Flash",
        65_536,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-3.7-flash",
    ),
    gemini_model(
        "gemini-3.6-flash",
        "Gemini 3.6 Flash",
        65_536,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-3.6-flash",
    ),
    gemini_model(
        "gemini-3.5-flash",
        "Gemini 3.5 Flash",
        65_536,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-3.5-flash",
    ),
    gemini_model(
        "gemini-3.5-flash-lite",
        "Gemini 3.5 Flash Lite",
        65_536,
        GeminiProfile::High,
        "https://aistudio.google.com/docs/models/gemini-3.5-flash-lite",
    ),
];

pub fn models() -> &'static [CatalogModel] {
    MODELS
}

/// IDs are exact within a provider. Do not silently resolve an unknown ID to
/// another model, because that would change the selected billing and behavior.
pub fn find(provider: &str, id: &str) -> Option<&'static CatalogModel> {
    MODELS
        .iter()
        .find(|model| model.provider == provider && model.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn entries_have_unique_provider_ids_and_published_limits() {
        let mut identities = HashSet::new();
        for model in models() {
            assert!(identities.insert((model.provider, model.id)));
            assert!(model.context_window > model.max_output_tokens);
            assert!(matches!(model.checked_on, CHECKED_ON | DIRECT_CHECKED_ON));
            assert!(model.source_url.starts_with("https://"));
            assert!(model.endpoint.starts_with("https://"));
            assert!(model.api_key_env.ends_with("_API_KEY"));
        }
    }

    #[test]
    fn lookup_is_exact() {
        assert_eq!(
            find("openai", "gpt-5.4").map(|model| model.label),
            Some("GPT-5.4")
        );
        assert!(find("anthropic", "gpt-5.4").is_none());
        assert!(find("openai", "gpt-5").is_none());
        assert_eq!(
            find("deepseek", "deepseek-flash").map(|model| model.wire),
            Some(CatalogWire::DeepSeekChat)
        );
        assert_eq!(
            find("xiaomi", "mimo-v2.6-flash").map(|model| model.wire),
            Some(CatalogWire::MiMoChat)
        );
        assert_eq!(
            find("openrouter", "openai/gpt-5.4").map(|model| model.endpoint),
            Some(OPENROUTER_ENDPOINT)
        );
    }

    #[test]
    fn direct_gemini_profiles_have_exact_limits_and_prefer_neon() {
        use GeminiProfile::{High, XHigh};

        let google = models().iter().filter(|model| model.provider == "google");
        assert_eq!(google.clone().next().unwrap().id, "gemini-4-neon");
        let expected = [
            ("gemini-4-neon", 65_536, XHigh),
            ("gemini-4-hydrogen", 65_536, XHigh),
            ("gemini-4-carbon", 32_768, High),
            ("gemini-4-argon", 32_768, High),
            ("gemini-3.8-flash", 65_536, High),
            ("gemini-3.7-flash", 65_536, High),
            ("gemini-3.6-flash", 65_536, High),
            ("gemini-3.5-flash", 65_536, High),
            ("gemini-3.5-flash-lite", 65_536, High),
        ];
        assert_eq!(google.count(), expected.len());
        for (id, output, profile) in expected {
            let model = find("google", id).unwrap();
            assert_eq!(model.context_window, 1_048_576, "{id}");
            assert_eq!(model.max_output_tokens, output, "{id}");
            assert!(model.image_input, "{id}");
            assert_eq!(GeminiProfile::for_model(id), Some(profile), "{id}");
        }
        for id in ["Gemini-4-Neon", "gemini-4", "gemini-4-neon-custom"] {
            assert!(find("google", id).is_none(), "{id}");
            assert_eq!(GeminiProfile::for_model(id), None, "{id}");
        }
    }
}
