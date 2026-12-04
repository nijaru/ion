use std::{collections::VecDeque, future::Future, pin::Pin, sync::Mutex};

use futures_core::Stream;
use futures_util::stream;
use ion_wire::{Request, Response, StreamEvent, WireError, http::HttpClient};

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, WireError>> + Send>>;
pub type StreamFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EventStream, WireError>> + Send + 'a>>;

pub trait ModelProvider: Send + Sync {
    fn stream(&self, req: Request) -> StreamFuture<'_>;
}

impl<P: ModelProvider + ?Sized> ModelProvider for std::sync::Arc<P> {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        (**self).stream(req)
    }
}

#[derive(Clone)]
pub struct HttpProvider(HttpClient);

impl HttpProvider {
    pub fn new(client: HttpClient) -> Self {
        Self(client)
    }
}

impl ModelProvider for HttpProvider {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        Box::pin(async move { Ok(Box::pin(self.0.stream(&req).await?) as EventStream) })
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
