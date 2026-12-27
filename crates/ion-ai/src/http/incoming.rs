use std::{collections::VecDeque, time::Duration};

use bytes::Bytes;
use tokio::time::{Instant, timeout, timeout_at};

use super::{SSE_BYTES, Secrets, WireFormat, diagnostic::request_id, transport};
use crate::{
    ProviderId, Response, SseDecoder, SseEvent, StreamEvent, WireError,
    codec::{Frame, anthropic, chat, gemini, responses, truncated},
};

pub(super) struct Incoming {
    secrets: Secrets,
    id: String,
    idle: Option<Duration>,
    active: Option<(reqwest::Response, Decoder)>,
    eof: bool,
    chunk: Bytes,
    sse: SseDecoder,
    frames: VecDeque<(SseEvent, bool)>,
    out: VecDeque<StreamEvent>,
}

impl Incoming {
    pub(super) fn new(
        body: reqwest::Response,
        wire: WireFormat,
        provider: ProviderId,
        model: &str,
        secrets: Secrets,
        idle: Option<Duration>,
    ) -> Self {
        Self {
            id: request_id(body.headers(), &secrets),
            secrets,
            idle,
            active: Some((body, Decoder::new(wire, provider, model))),
            eof: false,
            chunk: Bytes::new(),
            sse: SseDecoder::new(),
            frames: VecDeque::new(),
            out: VecDeque::new(),
        }
    }

    pub(super) fn redact(&self, err: WireError) -> WireError {
        self.secrets.stream_error(err, &self.id)
    }

    pub(super) async fn next(&mut self) -> Result<Option<StreamEvent>, WireError> {
        self.receive().await.map_err(|err| self.redact(err))
    }

    async fn receive(&mut self) -> Result<Option<StreamEvent>, WireError> {
        let mut deadline = self.idle.map(|idle| Instant::now() + idle);
        loop {
            if let Some(ev) = self.out.pop_front() {
                return Ok(Some(ev));
            }
            let Some((body, codec)) = &mut self.active else {
                return Ok(None);
            };
            // Buffered comments and silent frames may never return an event
            // to the caller's cancellation loop or wait for socket readiness.
            tokio::task::consume_budget().await;
            if deadline.is_some_and(|at| Instant::now() >= at) {
                return Err(idle_timeout());
            }
            if let Some((ev, from_eof)) = self.frames.pop_front() {
                if ev.data.len() + ev.event.as_ref().map_or(0, String::len) > SSE_BYTES {
                    return Err(frame_limit());
                }
                let frame = match codec.frame(&ev) {
                    Ok(frame) => frame,
                    Err(WireError::Protocol(_))
                        if from_eof
                            && ev.data != crate::sse::INVALID_DATA
                            && serde_json::from_str::<serde_json::Value>(&ev.data)
                                .is_err_and(|err| err.is_eof()) =>
                    {
                        return Err(truncated("provider closed an incomplete SSE event"));
                    }
                    Err(err) => return Err(err),
                };
                let done = frame.done();
                if let Frame::Progress(out) = frame {
                    deadline = self.idle.map(|idle| Instant::now() + idle);
                    if done && let Some((body, _)) = self.active.take() {
                        self.frames.clear();
                        if !self.eof {
                            drain(body, std::mem::take(&mut self.chunk).len()).await;
                        }
                    }
                    self.out = out.into();
                }
                continue;
            }
            if self.sse.buffered() > SSE_BYTES {
                return Err(frame_limit());
            }
            if self.eof {
                return self
                    .active
                    .take()
                    .map(|(_, codec)| codec.finish().map(StreamEvent::Done))
                    .transpose();
            }
            if self.chunk.is_empty() {
                let chunk = match deadline {
                    Some(at) => timeout_at(at, body.chunk())
                        .await
                        .map_err(|_| idle_timeout())?,
                    None => body.chunk().await,
                };
                match chunk.map_err(transport)? {
                    Some(chunk) => self.chunk = chunk,
                    None => {
                        self.eof = true;
                        if let Some(ev) = self.sse.finish() {
                            self.frames.push_back((ev, true));
                        } else if self.sse.buffered() != 0 {
                            return Err(truncated("provider closed an incomplete SSE event"));
                        }
                        continue;
                    }
                }
            }
            let buf = self.chunk.split_to(self.chunk.len().min(8192));
            self.frames
                .extend(self.sse.feed(&buf).into_iter().map(|ev| (ev, false)));
        }
    }
}

async fn drain(mut body: reqwest::Response, buffered: usize) {
    let mut left = 8192usize.saturating_sub(buffered);
    let _ = timeout(Duration::from_millis(50), async {
        while left > 0 {
            let Ok(Some(chunk)) = body.chunk().await else {
                break;
            };
            left = left.saturating_sub(chunk.len());
        }
    })
    .await;
}

enum Decoder {
    Responses(responses::ResponsesDecoder),
    Anthropic(anthropic::AnthropicDecoder),
    Gemini(gemini::GeminiDecoder),
    Chat(chat::ChatDecoder),
}

impl Decoder {
    fn new(wire: WireFormat, provider: ProviderId, model: &str) -> Self {
        match wire {
            WireFormat::Responses => {
                Self::Responses(responses::ResponsesDecoder::for_model(provider, model))
            }
            WireFormat::CodexResponses => Self::Responses(
                responses::ResponsesDecoder::for_codex_model(provider, model),
            ),
            WireFormat::Anthropic => {
                Self::Anthropic(anthropic::AnthropicDecoder::for_model(provider, model))
            }
            WireFormat::Gemini => Self::Gemini(gemini::GeminiDecoder::for_model(provider, model)),
            WireFormat::ChatCompletions => {
                Self::Chat(chat::ChatDecoder::for_model(provider, model))
            }
        }
    }

    fn frame(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        match self {
            Self::Responses(d) => d.frame(ev),
            Self::Anthropic(d) => d.frame(ev),
            Self::Gemini(d) => d.frame(ev),
            Self::Chat(d) => d.frame(ev),
        }
    }

    fn finish(self) -> Result<Response, WireError> {
        match self {
            Self::Responses(d) => d.finish(),
            Self::Anthropic(d) => d.finish(),
            Self::Gemini(d) => d.finish(),
            Self::Chat(d) => d.finish(),
        }
    }
}

fn frame_limit() -> WireError {
    WireError::Protocol("provider SSE event exceeds 16 MiB".into())
}

fn idle_timeout() -> WireError {
    WireError::Transport("provider SSE stream timed out without progress".into())
}
