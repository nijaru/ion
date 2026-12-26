use super::{HttpClient, invalid};
use crate::{
    Request, WireError, WireFormat,
    codec::{anthropic, chat, gemini},
};
use std::net::{Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

#[derive(Clone)]
pub struct Endpoint {
    pub wire: WireFormat,
    pub base_url: Url,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub chat_token_field: Option<String>,
    pub chat_reasoning: Option<chat::Reasoning>,
}

impl HttpClient {
    pub fn supports_inline_settings(&self, model: &str) -> bool {
        if self.wire == WireFormat::Anthropic {
            return self.supports_tool_mask(model);
        }
        self.wire == WireFormat::Responses
            && self.resource.as_str() == "https://api.openai.com/v1/responses"
            && matches!(
                model,
                "gpt-6-astra"
                    | "gpt-6-sol"
                    | "gpt-6-luna"
                    | "gpt-6.1-sol"
                    | "gpt-6.1-terra"
                    | "gpt-6.2-astra"
                    | "gpt-6.2-sol"
                    | "gpt-6.3-astra"
            )
    }

    pub fn supports_tool_mask(&self, model: &str) -> bool {
        match (self.wire, self.resource.as_str()) {
            (WireFormat::Responses, "https://api.openai.com/v1/responses") => true,
            (WireFormat::Gemini, "https://generativelanguage.googleapis.com/v1beta/models") => {
                gemini::unversioned_levels(model).is_some()
                    || matches!(
                        gemini::model_id(model),
                        "gemini-3.1-pro-preview"
                            | "gemini-3-flash-preview"
                            | "gemini-4-hydrogen"
                            | "gemini-4-neon"
                            | "gemini-4-carbon"
                    )
            }
            (WireFormat::Anthropic, "https://api.anthropic.com/v1/messages") => {
                anthropic::supports_inline_tools(model)
            }
            _ => false,
        }
    }

    pub fn route(&self) -> (&Url, WireFormat, Option<&str>) {
        (&self.base_url, self.wire, self.chat_token_field.as_deref())
    }

    pub(super) fn validate_features(&self, req: &Request) -> Result<bool, WireError> {
        if req.settings_history.is_some() && !self.supports_inline_settings(&req.model.model.0) {
            return Err(invalid("this route cannot apply inline settings"));
        }
        let masked =
            !req.inactive_tools.is_empty() || req.tool_history.is_some() || req.validated_tools;
        if masked && !self.supports_tool_mask(&req.model.model.0)
            || req.tool_history.is_some()
                && !(self.wire == WireFormat::Anthropic
                    || self.wire == WireFormat::Responses && req.settings_history.is_some())
            || req.validated_tools && self.wire != WireFormat::Gemini
        {
            return Err(invalid("this route cannot mask tool declarations"));
        }
        Ok(masked)
    }

    pub(super) fn url(&self, model: &str) -> Result<Url, WireError> {
        let model = validate_model(self.wire, model)?;
        let mut url = self.resource.clone();
        if self.wire == WireFormat::Gemini {
            url.path_segments_mut()
                .map_err(|_| invalid("provider URL is not a base URL"))?
                .push(&format!("{model}:streamGenerateContent"));
            let query: Vec<_> = url
                .query_pairs()
                .filter(|(k, _)| k != "alt")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(query)
                .append_pair("alt", "sse");
        }
        Ok(url)
    }
}

pub(super) fn resource_url(base: &Url, wire: WireFormat) -> Result<Url, WireError> {
    let mut url = base.clone();
    url.set_fragment(None);
    let resource = match wire {
        WireFormat::Responses | WireFormat::CodexResponses => "responses",
        WireFormat::Anthropic => "messages",
        WireFormat::Gemini => "models",
        WireFormat::ChatCompletions => "chat/completions",
    };
    let root = url.path() == "/";
    let mut path = url
        .path_segments_mut()
        .map_err(|_| invalid("provider URL is not a base URL"))?;
    path.pop_if_empty();
    if root && wire != WireFormat::CodexResponses {
        path.push(if wire == WireFormat::Gemini {
            "v1beta"
        } else {
            "v1"
        });
    }
    path.extend(resource.split('/'));
    drop(path);
    Ok(url)
}

pub(super) fn validate_url(url: &Url, authenticated: bool) -> Result<(), WireError> {
    let loopback = matches!(url.host(), Some(Host::Domain("localhost")))
        || matches!(url.host(), Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST)
        || matches!(url.host(), Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST);
    if !(url.scheme() == "https" || (url.scheme() == "http" && (!authenticated || loopback)))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            "provider URL must use HTTP(S) without userinfo and HTTPS or direct loopback for authentication",
        ));
    }
    Ok(())
}

impl Endpoint {
    pub fn validate_authenticated_url(&self) -> Result<(), WireError> {
        validate_url(&self.base_url, true)
    }

    pub fn validate(&self) -> Result<(), WireError> {
        self.validate_settings()?;
        self.headers().map(|_| ())
    }

    pub fn validate_model(&self, model: &str) -> Result<(), WireError> {
        validate_model(self.wire, model).map(|_| ())
    }

    pub(super) fn validate_settings(&self) -> Result<(), WireError> {
        let authenticated = self.wire == WireFormat::CodexResponses
            || self.api_key.is_some()
            || self.headers.iter().any(|(name, _)| {
                ["authorization", "x-api-key", "x-goog-api-key"]
                    .iter()
                    .any(|header| name.eq_ignore_ascii_case(header))
            });
        validate_url(&self.base_url, authenticated)?;
        if self.chat_reasoning.is_some() && self.wire != WireFormat::ChatCompletions {
            return Err(WireError::InvalidRequest(
                "chat_reasoning requires chat wire format".into(),
            ));
        }
        if self.wire == WireFormat::ChatCompletions
            && let Some(field) = &self.chat_token_field
        {
            chat::validate_token_field(field)?;
        }
        Ok(())
    }
}

fn validate_model(wire: WireFormat, model: &str) -> Result<&str, WireError> {
    if model.trim().is_empty() || model.chars().any(char::is_control) {
        return Err(invalid("invalid model ID"));
    }
    if wire == WireFormat::Gemini {
        let model = gemini::model_id(model);
        if model.is_empty()
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid("invalid Gemini model ID"));
        }
        return Ok(model);
    }
    Ok(model)
}
