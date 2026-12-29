//! An accepted provider and wire, never a model name, authorize native search.
use super::{Mode, Plan, Provider, Request};
use crate::{config::Route, web::providers::deepseek};
use ion_ai::WireFormat;

pub(in crate::web) struct Adapter {
    pub product: Provider,
    pub provider: &'static str,
    pub wire: WireFormat,
    api: Api,
}

enum Api {
    Model { domains: Domains, fresh: bool },
    // The active connection supplies credentials for the standalone search API.
    DeepSeek,
}
enum Domains {
    Both,
    Either,
    Neither,
}

pub(in crate::web) const ADAPTERS: &[Adapter] = &[
    Adapter {
        product: Provider::Codex,
        provider: "openai-codex",
        wire: WireFormat::CodexResponses,
        api: Api::Model {
            domains: Domains::Both,
            fresh: false,
        },
    },
    Adapter {
        product: Provider::OpenAi,
        provider: "openai",
        wire: WireFormat::Responses,
        api: Api::Model {
            domains: Domains::Both,
            fresh: true,
        },
    },
    Adapter {
        product: Provider::Anthropic,
        provider: "anthropic",
        wire: WireFormat::Anthropic,
        api: Api::Model {
            domains: Domains::Either,
            fresh: true,
        },
    },
    Adapter {
        product: Provider::Gemini,
        provider: "google",
        wire: WireFormat::Gemini,
        api: Api::Model {
            domains: Domains::Neither,
            fresh: true,
        },
    },
    Adapter {
        product: Provider::Meta,
        provider: "meta",
        wire: WireFormat::Responses,
        api: Api::Model {
            domains: Domains::Neither,
            fresh: false,
        },
    },
    Adapter {
        product: Provider::DeepSeek,
        provider: "deepseek",
        wire: WireFormat::ChatCompletions,
        api: Api::DeepSeek,
    },
    Adapter {
        product: Provider::OpenRouter,
        provider: "openrouter",
        wire: WireFormat::ChatCompletions,
        api: Api::Model {
            domains: Domains::Neither,
            fresh: false,
        },
    },
];

impl Adapter {
    pub fn matches(&self, route: &Route) -> bool {
        route.provider == self.provider && route.wire == self.wire
    }

    pub fn is_model(&self) -> bool {
        matches!(self.api, Api::Model { .. })
    }

    pub fn streams(&self) -> bool {
        self.product == Provider::OpenAi
    }

    pub fn grounding_links(&self) -> bool {
        self.wire == WireFormat::Gemini
    }

    pub fn plan(&'static self, r: &Request) -> Result<Plan, &'static str> {
        let Api::Model { ref domains, fresh } = self.api else {
            return deepseek::plan(r);
        };
        if r.date_range.any() {
            return Err("cannot filter dates");
        }
        match domains {
            Domains::Neither if r.has_domains() => return Err("cannot filter domains"),
            Domains::Either if !r.domains.include.is_empty() && !r.domains.exclude.is_empty() => {
                return Err("cannot combine include and exclude domains");
            }
            _ => (),
        }
        Ok(Plan::Model {
            adapter: self,
            prefer_recent: fresh && r.mode == Mode::Fresh,
        })
    }
}

impl Provider {
    pub(in crate::web) fn adapter(self) -> Option<&'static Adapter> {
        ADAPTERS.iter().find(|a| a.product == self)
    }

    pub(in crate::web) fn is_model(self) -> bool {
        self.adapter().is_some_and(Adapter::is_model)
    }
}
