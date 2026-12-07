use std::{collections::VecDeque, future::Future, pin::Pin, sync::Mutex};

use futures_core::Stream;
use futures_util::stream;
use ion_wire::{
    Request, Response, StreamEvent, WireError, WireFormat,
    http::{Endpoint, HttpClient, HttpRetryConfig},
};

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, WireError>> + Send>>;
pub type StreamFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EventStream, WireError>> + Send + 'a>>;

pub trait ModelProvider: Send + Sync {
    fn stream(&self, req: Request) -> StreamFuture<'_>;

    fn available(&self) -> bool {
        true
    }

    /// The API used for requests and native replay. Declare it when wrapping a wire codec.
    fn wire_format(&self) -> Option<WireFormat> {
        None
    }

    /// Omit this when the upstream replay partition is unknown; public history still works.
    fn replay_scope(&self) -> Option<ion_wire::ReplayScope> {
        None
    }

    fn execution_identity(&self) -> &str {
        std::any::type_name::<Self>()
    }
}

impl<P: ModelProvider + ?Sized> ModelProvider for std::sync::Arc<P> {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        (**self).stream(req)
    }

    fn wire_format(&self) -> Option<WireFormat> {
        (**self).wire_format()
    }

    fn replay_scope(&self) -> Option<ion_wire::ReplayScope> {
        (**self).replay_scope()
    }

    fn execution_identity(&self) -> &str {
        (**self).execution_identity()
    }

    fn available(&self) -> bool {
        (**self).available()
    }
}

#[derive(Clone)]
pub struct HttpProvider {
    client: HttpClient,
    route: String,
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
        let route = serde_json::json!([url.as_str(), query, wire, chat_token_field,]).to_string();
        let client = client.with_retry(HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        });
        Self { client, route }
    }
}

impl ModelProvider for HttpProvider {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(self.client.route().1)
    }

    fn replay_scope(&self) -> Option<ion_wire::ReplayScope> {
        self.client.replay_scope(None)
    }

    fn execution_identity(&self) -> &str {
        &self.route
    }

    fn stream(&self, req: Request) -> StreamFuture<'_> {
        Box::pin(async move { Ok(Box::pin(self.client.stream(&req).await?) as EventStream) })
    }
}

#[derive(Default)]
pub struct ScriptedProvider {
    script: Mutex<Script>,
}

#[derive(Default)]
struct Script {
    streams: VecDeque<Result<EventStream, WireError>>,
    requests: Vec<Request>,
}

impl ScriptedProvider {
    pub fn new(responses: impl IntoIterator<Item = Response>) -> Self {
        Self {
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

    pub fn requests(&self) -> Vec<Request> {
        self.script
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .requests
            .clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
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
