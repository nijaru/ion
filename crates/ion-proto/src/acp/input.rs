use std::{collections::VecDeque, io};

use tokio::io::AsyncBufRead;
use tokio_util::sync::CancellationToken;

use super::wire::{Fault, Request};
use crate::{
    ProtoError,
    framing::{Line, QUEUE},
};

pub(super) struct Input<R> {
    reader: R,
    line: Line,
    pending: VecDeque<Request>,
    stop: CancellationToken,
}

impl<R: AsyncBufRead + Unpin> Input<R> {
    pub fn new(reader: R, stop: CancellationToken) -> Self {
        Self {
            reader,
            line: Line::default(),
            pending: VecDeque::new(),
            stop,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Request>, ProtoError> {
        if self.stop.is_cancelled() {
            return Ok(None);
        }
        match self.pending.pop_front() {
            Some(req) => Ok(Some(req)),
            None => self.read().await,
        }
    }

    pub async fn during<T>(
        &mut self,
        target: Option<(&str, &CancellationToken)>,
        work: impl Future<Output = T>,
    ) -> Result<T, ProtoError> {
        let mut stale_partial = self.line.pending();
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                req = self.read() => {
                    let req = req?.ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
                    let stale = std::mem::take(&mut stale_partial);
                    match req {
                        Request::Cancel(req) => {
                            if !stale && let Some((id, token)) = target && req.session_id == id {
                                token.cancel();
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
                out = &mut work => return Ok(out),
            }
        }
    }

    async fn read(&mut self) -> Result<Option<Request>, ProtoError> {
        let frame = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(None),
            frame = self.line.read(&mut self.reader) => frame,
        };
        match frame {
            Ok(None) => Ok(None),
            Ok(Some(_)) => {
                let req = Request::parse(&self.line.buf);
                self.line.buf.clear();
                Ok(Some(req))
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                Ok(Some(Request::Invalid(Fault::parse(err))))
            }
            Err(err) => Err(err.into()),
        }
    }
}
