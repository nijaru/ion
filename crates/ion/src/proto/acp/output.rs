use std::io;

use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::proto::{
    ProtoError,
    framing::{OUTPUT_TIMEOUT, write_frame},
};

pub(super) struct Frame {
    pub bytes: Vec<u8>,
    pub flushed: Option<oneshot::Sender<()>>,
}

pub(super) type Sender = mpsc::Sender<Frame>;

pub(super) async fn pump(
    mut writer: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Frame>,
) -> Result<(), ProtoError> {
    while let Some(frame) = rx.recv().await {
        timeout(OUTPUT_TIMEOUT, write_frame(&mut writer, frame.bytes))
            .await
            .map_err(|_| ProtoError::Backpressure)??;
        if let Some(tx) = frame.flushed {
            let _ = tx.send(());
        }
    }
    Ok(())
}

pub(super) fn disconnected() -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}
