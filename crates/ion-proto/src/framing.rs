use std::{io, time::Duration};

use serde::Serialize;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::ProtoError;

pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const QUEUE: usize = 16;
pub(crate) const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads through LF and rejects an unfinished frame at EOF.
pub async fn read_line_lf<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<usize>> {
    buf.clear();
    let mut discard = false;
    scan(reader, buf, &mut discard, max_bytes, false).await
}

pub(crate) async fn read_peer_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
) -> io::Result<Option<usize>> {
    buf.clear();
    scan(reader, buf, &mut false, MAX_LINE_BYTES, true).await
}

#[derive(Default)]
pub(crate) struct Line {
    pub(crate) buf: Vec<u8>,
    discard: bool,
}

impl Line {
    // The cursor belongs to the caller so selecting away from a read preserves partial input.
    pub(crate) async fn read(
        &mut self,
        reader: &mut (impl AsyncBufRead + Unpin),
    ) -> io::Result<Option<usize>> {
        scan(
            reader,
            &mut self.buf,
            &mut self.discard,
            MAX_LINE_BYTES,
            false,
        )
        .await
    }
}

async fn scan(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    discard: &mut bool,
    max: usize,
    fail_fast: bool,
) -> io::Result<Option<usize>> {
    loop {
        let bytes = reader.fill_buf().await?;
        let eof = bytes.is_empty();
        let lf = bytes.iter().position(|&b| b == b'\n');
        let n = lf.unwrap_or(bytes.len());
        if !*discard {
            if buf.len().saturating_add(n) > max {
                *discard = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&bytes[..n]);
            }
        }
        reader.consume(n + usize::from(lf.is_some()));
        if eof || lf.is_some() || (fail_fast && *discard) {
            if std::mem::take(discard) {
                buf.clear();
                return Err(io::Error::new(
                    if eof {
                        io::ErrorKind::UnexpectedEof
                    } else {
                        io::ErrorKind::InvalidData
                    },
                    "line exceeds byte limit",
                ));
            }
            if eof {
                if buf.is_empty() {
                    return Ok(None);
                }
                buf.clear();
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "line is missing its LF delimiter",
                ));
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(buf.len()));
        }
        tokio::task::consume_budget().await;
    }
}

pub async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), ProtoError> {
    write_frame(writer, encode(msg, MAX_LINE_BYTES)?).await?;
    Ok(())
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), mut buf: Vec<u8>) -> io::Result<()> {
    buf.push(b'\n');
    writer.write_all(&buf).await?;
    writer.flush().await
}

pub(crate) struct Frame {
    pub bytes: Vec<u8>,
    /// ACP responses gate the next request on a completed flush, not enqueue.
    pub flushed: Option<oneshot::Sender<()>>,
}

impl From<Vec<u8>> for Frame {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            flushed: None,
        }
    }
}

pub(crate) async fn pump(
    mut writer: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<impl Into<Frame>>,
) -> Result<(), ProtoError> {
    while let Some(frame) = rx.recv().await {
        let Frame { bytes, flushed } = frame.into();
        timeout(OUTPUT_TIMEOUT, write_frame(&mut writer, bytes))
            .await
            .map_err(|_| ProtoError::Backpressure)??;
        if let Some(tx) = flushed {
            let _ = tx.send(());
        }
    }
    Ok(())
}

pub(crate) async fn finish(
    writer: impl Future<Output = Result<(), ProtoError>>,
) -> Result<(), ProtoError> {
    timeout(OUTPUT_TIMEOUT, writer)
        .await
        .map_err(|_| ProtoError::Backpressure)?
}

pub(crate) fn encode(msg: &impl Serialize, max: usize) -> Result<Vec<u8>, ProtoError> {
    let mut buf = Bounded {
        bytes: Vec::new(),
        max,
    };
    match serde_json::to_writer(&mut buf, msg) {
        Ok(()) => Ok(buf.bytes),
        Err(err) if err.io_error_kind() == Some(io::ErrorKind::WriteZero) => {
            Err(ProtoError::FrameTooLarge)
        }
        Err(err) => Err(err.into()),
    }
}

struct Bounded {
    bytes: Vec<u8>,
    max: usize,
}

impl io::Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.max - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_frame_times_out_without_acknowledging_flush() {
        let (writer, _reader) = tokio::io::duplex(1);
        let (tx, rx) = mpsc::channel(1);
        let (flushed, receipt) = oneshot::channel();
        tx.try_send(Frame {
            bytes: vec![b'x'],
            flushed: Some(flushed),
        })
        .unwrap();
        drop(tx);
        let start = tokio::time::Instant::now();
        assert!(matches!(
            pump(writer, rx).await,
            Err(ProtoError::Backpressure)
        ));
        assert!(start.elapsed() >= OUTPUT_TIMEOUT);
        assert!(receipt.await.is_err());
    }
}
