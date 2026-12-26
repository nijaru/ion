use crate::{Result, terminal_text::Filter};
use ion_agent::CancellationToken;
use ion_proto::acp::client::SessionUpdate;
use serde::Serialize;
use serde_json::Value;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
const OUTPUT_QUEUE: usize = 1024;
const OUTPUT_BYTES: usize = 8 * 1024 * 1024;
pub(super) const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn channel(
    cancel: &CancellationToken,
    json: bool,
    out: impl AsyncWrite + Unpin,
    tty: bool,
) -> (Updates<'_>, impl Future<Output = Result<()>>) {
    let (tx, rx) = mpsc::channel(OUTPUT_QUEUE);
    let bytes = Arc::new(AtomicUsize::new(0));
    (
        Updates::new(tx, bytes.clone(), OUTPUT_BYTES, cancel, json),
        write(out, rx, bytes, tty),
    )
}
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Event {
    Initialized {
        agent: Value,
    },
    Session {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        config_options: Option<Vec<Value>>,
    },
    Update {
        session_id: String,
        update: SessionUpdate,
    },
    Done {
        session_id: String,
        stop_reason: String,
    },
    #[serde(skip)]
    End,
}

enum Queued {
    Json(Vec<u8>),
    Text(String),
    End,
}

impl Queued {
    fn bytes(&self) -> usize {
        match self {
            Self::Json(buf) => buf.len(),
            Self::Text(text) => text.len(),
            Self::End => 0,
        }
    }
}

pub(super) struct Updates<'a> {
    tx: mpsc::Sender<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
    cancel: &'a CancellationToken,
    json: bool,
    err: Option<io::Error>,
}

impl<'a> Updates<'a> {
    fn new(
        tx: mpsc::Sender<Queued>,
        queued_bytes: Arc<AtomicUsize>,
        max_bytes: usize,
        cancel: &'a CancellationToken,
        json: bool,
    ) -> Self {
        Self {
            tx,
            queued_bytes,
            max_bytes,
            cancel,
            json,
            err: None,
        }
    }

    pub(super) async fn send(&self, ev: Event) -> Result<()> {
        let item = match ev {
            Event::End => Queued::End,
            ev => {
                let mut buf = serde_json::to_vec(&ev)?;
                buf.push(b'\n');
                Queued::Json(buf)
            }
        };
        let bytes = item.bytes();
        self.queued_bytes.fetch_add(bytes, Ordering::AcqRel);
        if self.tx.send(item).await.is_err() {
            self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
            return Err(io::Error::other("ACP output closed").into());
        }
        Ok(())
    }

    pub(super) fn check(&mut self) -> io::Result<()> {
        self.err.take().map_or(Ok(()), Err)
    }

    pub(super) fn push(&mut self, id: &str, update: SessionUpdate) {
        if self.err.is_some() {
            return;
        }
        let item = if self.json {
            let Ok(mut buf) = serde_json::to_vec(&Event::Update {
                session_id: id.to_owned(),
                update,
            }) else {
                self.err = Some(io::Error::other("failed to encode ACP update"));
                self.cancel.cancel();
                return;
            };
            buf.push(b'\n');
            Queued::Json(buf)
        } else {
            match update {
                SessionUpdate::AgentMessageChunk(text) => Queued::Text(text),
                // Separate text across tool steps without adding blank lines before the first chunk.
                SessionUpdate::ToolCall { .. } => Queued::End,
                _ => return,
            }
        };
        let bytes = item.bytes();
        // ACP callbacks cannot wait for a slow output reader without blocking cancellation.
        if !reserve_bytes(&self.queued_bytes, bytes, self.max_bytes) {
            self.err = Some(io::Error::other("ACP output fell behind peer updates"));
            self.cancel.cancel();
            return;
        }
        if let Err(err) = self.tx.try_send(item) {
            self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
            let msg = match err {
                mpsc::error::TrySendError::Full(_) => "ACP output fell behind peer updates",
                mpsc::error::TrySendError::Closed(_) => "ACP output closed",
            };
            self.err = Some(io::Error::other(msg));
            self.cancel.cancel();
        }
    }
}

fn reserve_bytes(queued: &AtomicUsize, bytes: usize, limit: usize) -> bool {
    let mut cur = queued.load(Ordering::Relaxed);
    loop {
        let Some(next) = cur.checked_add(bytes) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match queued.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

async fn write(
    mut out: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    tty: bool,
) -> Result<()> {
    let mut filter = tty.then(Filter::default);
    let mut newline = false;
    while let Some(ev) = rx.recv().await {
        let bytes = ev.bytes();
        let res: Result<()> = async {
            let buf = match ev {
                Queued::Text(text) => {
                    let text = match &mut filter {
                        Some(f) => f.strip(&text),
                        None => text,
                    };
                    if text.is_empty() {
                        return Ok(());
                    }
                    newline = !text.ends_with('\n');
                    text.into_bytes()
                }
                Queued::End => {
                    if let Some(f) = &mut filter {
                        *f = Filter::default();
                    }
                    if !std::mem::take(&mut newline) {
                        return Ok(());
                    }
                    vec![b'\n']
                }
                Queued::Json(buf) => buf,
            };
            timeout(OUTPUT_TIMEOUT, async {
                out.write_all(&buf).await?;
                out.flush().await
            })
            .await??;
            Ok(())
        }
        .await;
        queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
        res?;
    }
    if newline {
        timeout(OUTPUT_TIMEOUT, async {
            out.write_all(b"\n").await?;
            out.flush().await
        })
        .await??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_byte_budget_bounds_queued_updates_and_cancels() {
        let (tx, _rx) = mpsc::channel(OUTPUT_QUEUE);
        let queued = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let mut updates = Updates::new(tx, queued.clone(), 64, &cancel, false);
        updates.push("s", SessionUpdate::AgentMessageChunk("a".repeat(40)));
        assert!(!cancel.is_cancelled());
        assert_eq!(queued.load(Ordering::Acquire), 40);
        updates.push("s", SessionUpdate::AgentMessageChunk("b".repeat(40)));
        assert!(cancel.is_cancelled());
        assert_eq!(queued.load(Ordering::Acquire), 40);
        let err = updates.check().unwrap_err();
        assert!(err.to_string().contains("fell behind"));
    }
}
