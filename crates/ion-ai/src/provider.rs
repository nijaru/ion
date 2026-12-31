use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use crate::{
    Request, Response, StreamEvent, WireError, WireFormat,
    http::{Endpoint, HttpClient, HttpRetryConfig},
};
use futures_core::Stream;
use futures_util::stream;

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, WireError>> + Send>>;
pub type StreamFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EventStream, WireError>> + Send + 'a>>;

pub type CompactFuture<'a> =
    Pin<Box<dyn Future<Output = Result<crate::NativeSummary, WireError>> + Send + 'a>>;

pub trait ModelProvider: Send + Sync {
    /// Reject unsupported explicit settings before the runtime changes a session.
    /// Providers with no declared limits retain control over their own vocabulary.
    fn supports_effort(&self, _model: &str, _level: crate::Effort) -> bool {
        true
    }

    /// Passive, account-bound subscription telemetry. Never replayed.
    fn quota(&self) -> Option<crate::QuotaFeed> {
        None
    }

    /// Only opt in for routes supporting native checkpoint replay.
    fn supports_native_compaction(&self, _model: &str) -> bool {
        false
    }

    fn compact(&self, _req: Request) -> CompactFuture<'_> {
        Box::pin(async {
            Err(WireError::InvalidRequest(
                "native compaction unavailable".into(),
            ))
        })
    }

    /// Each transport attempt shares the same frozen input. Retain it only
    /// while needed, e.g. for a possible full replay before the first event.
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_>;

    /// Allow remote Responses storage and continuation on a known replay scope.
    fn store_responses(&self) -> bool {
        false
    }

    /// Native instruction updates, with per-message effort where supported.
    fn supports_inline_settings(&self, _model: &str) -> bool {
        false
    }

    /// Opt in only for routes enforcing native tool availability changes.
    /// On Responses, opting into both native settings and masks also enables
    /// developer-role additional_tools items for unmasked loadouts.
    fn supports_tool_mask(&self, _model: &str) -> bool {
        false
    }

    fn available(&self) -> bool {
        true
    }

    /// The API used for requests and native replay. Declare it when wrapping a wire codec.
    fn wire_format(&self) -> Option<WireFormat> {
        None
    }

    /// Omit this when the upstream replay partition is unknown; public history still works.
    fn replay_scope(&self) -> Option<crate::ReplayScope> {
        None
    }

    /// Recipient of public conversation history. Execution-only settings
    /// such as priority may change without moving data to a different party.
    /// Return (execution, recipient) together so admission samples identity once.
    fn routing_identities(&self) -> (&str, &str) {
        let id = self.execution_identity();
        (id, id)
    }

    fn execution_identity(&self) -> &str {
        std::any::type_name::<Self>()
    }
}

impl<P: ModelProvider + ?Sized> ModelProvider for Arc<P> {
    fn supports_effort(&self, model: &str, level: crate::Effort) -> bool {
        (**self).supports_effort(model, level)
    }

    fn quota(&self) -> Option<crate::QuotaFeed> {
        (**self).quota()
    }

    fn supports_native_compaction(&self, model: &str) -> bool {
        (**self).supports_native_compaction(model)
    }

    fn compact(&self, req: Request) -> CompactFuture<'_> {
        (**self).compact(req)
    }

    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        (**self).stream(req)
    }

    fn store_responses(&self) -> bool {
        (**self).store_responses()
    }

    fn wire_format(&self) -> Option<WireFormat> {
        (**self).wire_format()
    }

    fn replay_scope(&self) -> Option<crate::ReplayScope> {
        (**self).replay_scope()
    }

    fn routing_identities(&self) -> (&str, &str) {
        (**self).routing_identities()
    }

    fn execution_identity(&self) -> &str {
        (**self).execution_identity()
    }

    fn supports_inline_settings(&self, model: &str) -> bool {
        (**self).supports_inline_settings(model)
    }

    fn supports_tool_mask(&self, model: &str) -> bool {
        (**self).supports_tool_mask(model)
    }

    fn available(&self) -> bool {
        (**self).available()
    }
}

#[derive(Clone)]
pub struct HttpProvider {
    client: HttpClient,
    route: String,
    store_responses: bool,
    efforts: Option<(String, crate::EffortSet)>,
}

impl HttpProvider {
    pub fn new(endpoint: Endpoint) -> Result<Self, WireError> {
        Ok(Self::from_client(HttpClient::new(endpoint)?))
    }

    /// The runtime owns model retries, so the client's retry policy is disabled.
    pub fn from_client(client: HttpClient) -> Self {
        let (base_url, wire, chat_token_field) = client.route();
        let mut url = base_url.clone();
        url.set_fragment(None);
        let query: Vec<_> = url
            .query_pairs()
            .filter(|(name, _)| {
                let name = name.to_ascii_lowercase();
                !matches!(
                    name.as_str(),
                    "auth" | "authorization" | "key" | "sig" | "password" | "credential"
                ) && ![
                    "token",
                    "signature",
                    "secret",
                    "api_key",
                    "api-key",
                    "credential",
                ]
                .iter()
                .any(|secret| name.contains(secret))
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        let route = if let Some(identity) = client.routing_identity() {
            serde_json::json!([url.as_str(), query, wire, chat_token_field, identity])
        } else {
            serde_json::json!([url.as_str(), query, wire, chat_token_field])
        }
        .to_string();
        let client = client.with_retry(HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        });
        Self {
            client,
            route,
            store_responses: false,
            efforts: None,
        }
    }

    /// Distinguish a named credential source from the saved account on the
    /// same endpoint. Key rotation within that source does not change authority.
    pub fn with_credential_env(mut self, name: Option<&str>) -> Self {
        if let Some(name) = name {
            self.route = serde_json::json!([self.route, {"env":name}]).to_string();
        }
        self
    }

    /// Bind the accepted levels (including Off, if supported) to this model.
    pub fn with_efforts(mut self, model: String, levels: crate::EffortSet) -> Self {
        self.efforts = Some((model, levels));
        self
    }

    /// Opt in to provider-side retention for Responses continuation. This
    /// includes the first request and full replays after an expired ID.
    pub fn with_response_storage(mut self) -> Self {
        if !self.store_responses && self.client.route().1 == WireFormat::Responses {
            self.store_responses = true;
            self.route.push_str(":store");
        }
        self
    }
}

impl ModelProvider for HttpProvider {
    fn supports_effort(&self, model: &str, level: crate::Effort) -> bool {
        if let Some((bound, levels)) = &self.efforts
            && bound == model
        {
            return levels.contains(level);
        }
        match self.client.route().1 {
            WireFormat::Anthropic if level == crate::Effort::Off => {
                crate::codec::anthropic::supports_off(model)
            }
            WireFormat::Anthropic => {
                crate::codec::anthropic::supported_efforts(model).contains(&level)
            }
            WireFormat::Gemini if level == crate::Effort::Off => {
                crate::codec::gemini::supports_off(model)
            }
            WireFormat::Gemini => crate::codec::gemini::supported_efforts(model).contains(&level),
            WireFormat::Responses | WireFormat::CodexResponses if level == crate::Effort::Off => {
                crate::codec::responses::supports_off(model)
            }
            _ => true,
        }
    }

    fn supports_native_compaction(&self, model: &str) -> bool {
        self.client.supports_native_compaction(model)
    }

    fn compact(&self, req: Request) -> CompactFuture<'_> {
        Box::pin(async move { self.client.compact(&req).await })
    }

    fn store_responses(&self) -> bool {
        self.store_responses
    }

    fn supports_inline_settings(&self, model: &str) -> bool {
        self.client.supports_inline_settings(model)
    }

    fn supports_tool_mask(&self, model: &str) -> bool {
        self.client.supports_tool_mask(model)
    }

    fn wire_format(&self) -> Option<WireFormat> {
        Some(self.client.route().1)
    }

    fn replay_scope(&self) -> Option<crate::ReplayScope> {
        self.client.replay_scope(None)
    }

    fn execution_identity(&self) -> &str {
        &self.route
    }

    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        Box::pin(async move {
            self.client
                .stream_inner(req, &Default::default(), self.store_responses)
                .await
        })
    }
}

#[derive(Default)]
pub struct ScriptedProvider {
    identity: Option<String>,
    script: Mutex<Script>,
}

#[derive(Default)]
struct Script {
    streams: VecDeque<Result<EventStream, WireError>>,
    requests: Vec<Arc<Request>>,
}

impl ScriptedProvider {
    pub fn new(responses: impl IntoIterator<Item = Response>) -> Self {
        Self {
            identity: None,
            script: Mutex::new(Script {
                streams: responses
                    .into_iter()
                    .map(|resp| {
                        Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(resp))])) as EventStream)
                    })
                    .collect(),
                requests: Vec::new(),
            }),
        }
    }

    pub fn from_streams(streams: impl IntoIterator<Item = Result<EventStream, WireError>>) -> Self {
        Self {
            identity: None,
            script: Mutex::new(Script {
                streams: streams.into_iter().collect(),
                requests: Vec::new(),
            }),
        }
    }

    pub fn from_events(
        streams: impl IntoIterator<Item = Vec<Result<StreamEvent, WireError>>>,
    ) -> Self {
        Self::from_streams(
            streams
                .into_iter()
                .map(|events| Ok(Box::pin(stream::iter(events)) as EventStream)),
        )
    }

    /// Simulate responses at a specific destination in journal/reopen tests.
    pub fn at(mut self, provider: &dyn ModelProvider) -> Self {
        self.identity = Some(provider.execution_identity().to_owned());
        self
    }

    pub fn requests(&self) -> Vec<Arc<Request>> {
        self.script
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .requests
            .clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn execution_identity(&self) -> &str {
        self.identity
            .as_deref()
            .unwrap_or(std::any::type_name::<Self>())
    }

    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        let mut s = self.script.lock().unwrap_or_else(|err| err.into_inner());
        s.requests.push(req);
        let out = s.streams.pop_front().unwrap_or_else(|| {
            Err(WireError::InvalidRequest(
                "scripted provider exhausted".into(),
            ))
        });
        Box::pin(std::future::ready(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tool_changes_require_a_qualified_route() {
        for (base, wire, expected) in [
            ("https://api.openai.com", WireFormat::Responses, true),
            ("https://api.openai.com/v1/", WireFormat::Responses, true),
            (
                "https://api.openai.com/v1",
                WireFormat::CodexResponses,
                false,
            ),
            (
                "https://api.openai.com/custom",
                WireFormat::Responses,
                false,
            ),
            ("http://127.0.0.1:8080/v1", WireFormat::Responses, false),
            (
                "https://generativelanguage.googleapis.com/v1beta",
                WireFormat::Gemini,
                true,
            ),
            (
                "https://generativelanguage.googleapis.com/v1",
                WireFormat::Gemini,
                false,
            ),
            ("https://example.test/v1beta", WireFormat::Gemini, false),
            ("https://api.anthropic.com", WireFormat::Anthropic, true),
            (
                "https://api.anthropic.com/v1?route=test",
                WireFormat::Anthropic,
                false,
            ),
            ("https://example.test/v1", WireFormat::Anthropic, false),
        ] {
            let p = HttpProvider::new(Endpoint {
                wire,
                base_url: base.parse().unwrap(),
                api_key: None,
                headers: vec![],
                chat_token_field: None,
                chat_reasoning: None,
            })
            .unwrap();
            assert_eq!(
                p.supports_inline_settings("gpt-6.2-astra"),
                wire == WireFormat::Responses && expected,
                "{base}"
            );
            assert!(!p.supports_inline_settings("gpt-6.2-astra-custom"));
            assert!(!p.supports_inline_settings("gpt-5.5"));
            if wire == WireFormat::Gemini {
                assert_eq!(
                    p.supports_tool_mask("gemini-4-hydrogen"),
                    expected,
                    "{base}"
                );
                assert_eq!(
                    p.supports_tool_mask("gemini-3-flash-preview"),
                    expected,
                    "{base}"
                );
                assert_eq!(p.supports_tool_mask("models/gemini-4-neon"), expected);
                assert_eq!(p.supports_tool_mask("models/gemini-flash-latest"), expected);
                assert!(!p.supports_tool_mask("gemini-flash-latest-custom"));
                assert!(!p.supports_tool_mask("gemini-2.5-pro"));
                assert!(!p.supports_tool_mask("gemini-4-hydrogen-custom"));
                continue;
            }
            assert_eq!(p.supports_tool_mask("claude-opus-4-8"), expected, "{base}");
            if wire == WireFormat::Anthropic {
                assert_eq!(p.supports_inline_settings("claude-opus-5-5"), expected);
                for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
                    assert_eq!(p.supports_inline_settings(model), expected);
                    assert_eq!(p.supports_tool_mask(model), expected);
                }
                assert_eq!(p.supports_inline_settings("claude-opus-4-8"), expected);
                assert!(!p.supports_inline_settings("claude-opus-5-5-custom"));
                assert!(!p.supports_tool_mask("claude-sonnet-5"));
                assert!(!p.supports_tool_mask("claude-opus-4-8-other"));
            }
        }
    }

    #[test]
    fn changing_chat_reasoning_format_partitions_execution_and_replay() {
        let provider = |chat_reasoning| {
            HttpProvider::new(Endpoint {
                wire: WireFormat::ChatCompletions,
                base_url: "https://example.test/v1".parse().unwrap(),
                api_key: None,
                headers: vec![],
                chat_token_field: None,
                chat_reasoning,
            })
            .unwrap()
        };
        let standard = provider(None);
        let gateway = provider(Some(crate::codec::chat::Reasoning::DeepSeek));
        assert_ne!(standard.execution_identity(), gateway.execution_identity());
        assert_ne!(standard.replay_scope(), gateway.replay_scope());
    }

    #[test]
    fn declared_routing_headers_bind_execution_authority() {
        let provider = |org: &str, key: &str, declare: bool| {
            let endpoint = Endpoint {
                wire: WireFormat::Responses,
                base_url: "https://example.test/v1?region=us".parse().unwrap(),
                api_key: Some(key.into()),
                headers: vec![("x-org".into(), org.into())],
                chat_reasoning: None,
                chat_token_field: None,
            };
            let mut client = HttpClient::new(endpoint).unwrap();
            if declare {
                client = client.with_scope_headers(["x-org"]).unwrap();
            }
            HttpProvider::from_client(client)
        };
        let a = provider("a", "one", true);
        let named = |key, name| provider("a", key, true).with_credential_env(Some(name));
        assert_ne!(
            a.execution_identity(),
            named("one", "WORK").execution_identity()
        );
        assert_ne!(
            named("one", "PERSONAL").execution_identity(),
            named("one", "WORK").execution_identity()
        );
        assert_eq!(
            named("one", "WORK").execution_identity(),
            named("two", "WORK").execution_identity()
        );
        assert_ne!(
            a.execution_identity(),
            provider("b", "one", true).execution_identity()
        );
        assert_eq!(
            a.execution_identity(),
            provider("a", "two", true).execution_identity()
        );
        assert_eq!(
            provider("a", "one", false).execution_identity(),
            provider("b", "two", false).execution_identity()
        );
    }
}
