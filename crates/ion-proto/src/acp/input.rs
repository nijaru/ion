use std::{collections::VecDeque, io};

use tokio::io::AsyncBufRead;
use tokio_util::sync::CancellationToken;

use super::wire::{Call, Fault, Request};
use crate::{
    ProtoError,
    framing::{Line, QUEUE},
};

pub(super) struct Input<R> {
    reader: R,
    line: Line,
    pending: VecDeque<Request>,
    stop: CancellationToken,
    burst: usize,
    eof: bool,
}

impl<R: AsyncBufRead + Unpin> Input<R> {
    pub fn new(reader: R, stop: CancellationToken) -> Self {
        Self {
            reader,
            line: Line::default(),
            pending: VecDeque::new(),
            stop,
            burst: 0,
            eof: false,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Request>, ProtoError> {
        if self.stop.is_cancelled() {
            return Ok(None);
        }
        match self.pending.pop_front() {
            Some(req) => Ok(Some(req)),
            None if self.eof => Ok(None),
            None => self.read().await,
        }
    }

    pub fn eof(&self) -> bool {
        self.eof
    }

    pub async fn during<T>(
        &mut self,
        target: Option<(&str, &CancellationToken)>,
        work: impl Future<Output = T>,
    ) -> Result<T, ProtoError> {
        let stop = self.stop.clone();
        // A disconnect or framing error can drop work with admission still queued.
        let guard = target.map(|(_, token)| token.clone().drop_guard());
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return Err(super::output::disconnected().into()),
                req = self.read(), if !self.eof => {
                    let Some(req) = req? else {
                        self.eof = true;
                        if target.is_some() {
                            return Err(super::output::disconnected().into());
                        }
                        continue;
                    };
                    match req {
                        Request::Cancel(req) => {
                            if let Some((id, token)) = target && req.session_id == id {
                                token.cancel();
                            } else if let Some(prompt) = self.pending.iter_mut().find_map(|queued| {
                                match queued {
                                    Request::Call(_, Ok(Call::Prompt(p)))
                                        if p.target.session_id == req.session_id => Some(p),
                                    _ => None,
                                }
                            }) {
                                prompt.cancelled = true;
                            }
                        }
                        Request::Ignore => {}
                        req => {
                            if self.pending.len() == QUEUE {
                                return Err(ProtoError::Backpressure);
                            }
                            self.pending.push_back(req);
                        }
                    }
                }
                out = &mut work => {
                    if let Some(guard) = guard {
                        guard.disarm();
                    }
                    return Ok(out);
                },
            }
        }
    }

    async fn read(&mut self) -> Result<Option<Request>, ProtoError> {
        // Buffered notifications bypass the pending queue and can otherwise win every poll.
        if self.burst == QUEUE {
            self.burst = 0;
            tokio::task::yield_now().await;
        }
        let frame = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(None),
            frame = self.line.read(&mut self.reader) => frame,
        };
        match frame {
            Ok(None) => Ok(None),
            Ok(Some(_)) => {
                self.burst += 1;
                let req = Request::parse(&self.line.buf);
                self.line.buf.clear();
                Ok(Some(req))
            }
            // Only a complete rejected frame is recoverable. Queueing a
            // truncated frame as a request loses it when EOF stops active work.
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                Ok(Some(Request::Invalid(Fault::parse(err))))
            }
            Err(err) => Err(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn buffered_notifications_cannot_starve_a_cancelled_prompt() {
        let cancel = CancellationToken::new();
        let mut frames = b"{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s\"}}\n".to_vec();
        frames.extend(b"{\"jsonrpc\":\"2.0\",\"method\":\"notice\"}\n".repeat(QUEUE * 4));
        let mut input = Input::new(frames.as_slice(), CancellationToken::new());
        let res = input.during(Some(("s", &cancel)), cancel.cancelled()).await;
        assert!(res.is_ok(), "cancellation lost to EOF: {res:?}");
        assert!(!input.reader.is_empty());
    }
}
