use std::collections::VecDeque;

use bytes::Bytes;

use super::{SSE_BYTES, WireFormat, redact_error, transport};
use crate::{
    ProviderId, Response, SseDecoder, SseEvent, StreamEvent, WireError,
    codec::{anthropic, chat, gemini, responses, truncated},
};

pub(super) struct Incoming {
    api_key: Option<String>,
    body: reqwest::Response,
    chunk: Bytes,
    sse: SseDecoder,
    codec: Option<Decoder>,
    frames: VecDeque<SseEvent>,
    out: VecDeque<StreamEvent>,
}

impl Incoming {
    pub(super) fn new(
        body: reqwest::Response,
        wire: WireFormat,
        provider: ProviderId,
        api_key: Option<String>,
    ) -> Self {
        Self {
            api_key,
            body,
            chunk: Bytes::new(),
            sse: SseDecoder::new(),
            codec: Some(Decoder::new(wire, provider)),
            frames: VecDeque::new(),
            out: VecDeque::new(),
        }
    }

    pub(super) fn redact(&self, err: WireError) -> WireError {
        redact_error(err, self.api_key.as_deref())
    }

    pub(super) async fn next(&mut self) -> Result<Option<StreamEvent>, WireError> {
        self.receive().await.map_err(|err| self.redact(err))
    }

    async fn receive(&mut self) -> Result<Option<StreamEvent>, WireError> {
        loop {
            if let Some(ev) = self.out.pop_front() {
                return Ok(Some(ev));
            }
            let Some(codec) = &mut self.codec else {
                return Ok(None);
            };
            if let Some(ev) = self.frames.pop_front() {
                if ev.data.len() + ev.event.as_ref().map_or(0, String::len) > SSE_BYTES {
                    return Err(frame_limit());
                }
                let out = codec.feed(&ev)?;
                if matches!(out.last(), Some(StreamEvent::Done(_))) {
                    self.codec = None;
                    self.frames.clear();
                }
                self.out.extend(out);
                continue;
            }
            if self.sse.buffered() > SSE_BYTES {
                return Err(frame_limit());
            }
            if self.chunk.is_empty() {
                match self.body.chunk().await.map_err(transport)? {
                    Some(chunk) => self.chunk = chunk,
                    None => {
                        if self.sse.buffered() != 0 {
                            return Err(truncated("provider closed an incomplete SSE event"));
                        }
                        return self
                            .codec
                            .take()
                            .map(|codec| codec.finish().map(StreamEvent::Done))
                            .transpose();
                    }
                }
            }
            let buf = self.chunk.split_to(self.chunk.len().min(8192));
            self.frames.extend(self.sse.feed(&buf));
        }
    }
}

enum Decoder {
    Responses(responses::ResponsesDecoder),
    Anthropic(anthropic::AnthropicDecoder),
    Gemini(gemini::GeminiDecoder),
    Chat(chat::ChatDecoder),
}

impl Decoder {
    fn new(wire: WireFormat, provider: ProviderId) -> Self {
        match wire {
            WireFormat::Responses => Self::Responses(responses::ResponsesDecoder::new(provider)),
            WireFormat::Anthropic => Self::Anthropic(anthropic::AnthropicDecoder::new(provider)),
            WireFormat::Gemini => Self::Gemini(gemini::GeminiDecoder::new(provider)),
            WireFormat::ChatCompletions => Self::Chat(chat::ChatDecoder::new()),
        }
    }

    fn feed(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
        match self {
            Self::Responses(d) => d.feed(ev),
            Self::Anthropic(d) => d.feed(ev),
            Self::Gemini(d) => d.feed(ev),
            Self::Chat(d) => d.feed(ev),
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
