use super::{DISK_CAPTURE, MEMORY_CAPTURE, Opened, Owner, Source};
use crate::{Notice, RuntimeError};
use ion_session::{LiveTail, TurnId};
use std::{
    sync::{Arc, Weak},
    thread,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(in crate::actor) struct Lease {
    _sender: mpsc::Sender<Job>,
}
type Job = Box<dyn FnOnce(Result<&mut Owner, RuntimeError>) + Send>;

pub(in crate::actor) struct Store {
    // Only this handle keeps admission open. Accepted effects retain the
    // underlying sender, keeping the writer leased but not admitting new jobs.
    tx: Arc<mpsc::Sender<Job>>,
    thread: thread::JoinHandle<()>,
    port: Port,
}

impl std::ops::Deref for Store {
    type Target = Port;

    fn deref(&self) -> &Port {
        &self.port
    }
}

impl Store {
    pub(in crate::actor) async fn open(
        source: Source,
        session: Option<ion_session::SessionId>,
        notices: broadcast::Sender<Notice>,
        workspace: Option<String>,
    ) -> Result<(Self, Opened), RuntimeError> {
        let capture_limit = if matches!(source, Source::Memory(_)) {
            MEMORY_CAPTURE
        } else {
            DISK_CAPTURE
        };
        let (tx, mut rx) = mpsc::channel::<Job>(1);
        let (ready, open) = oneshot::channel();
        let fence = CancellationToken::new();
        let worker_fence = fence.clone();
        let thread = thread::Builder::new()
            .name("ion-store".into())
            .spawn(
                move || match Owner::open(source, session, notices, workspace.as_deref()) {
                    Ok((mut owner, opened)) => {
                        if ready.send(Ok(opened)).is_ok() {
                            while let Some(job) = rx.blocking_recv() {
                                // A prior commit can become uncertain while a job is queued.
                                // Neither reads nor live updates may use a stale projection.
                                if worker_fence.is_cancelled() {
                                    job(Err(ion_session::JournalError::Fenced.into()));
                                } else {
                                    job(Ok(&mut owner));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                },
            )?;
        let opened = open.await.map_err(|_| RuntimeError::Closed)??;
        let tx = Arc::new(tx);
        let port = Port {
            tx: Arc::downgrade(&tx),
            capture_limit,
            fence,
        };
        Ok((Self { tx, thread, port }, opened))
    }

    pub(in crate::actor) fn port(&self) -> Port {
        self.port.clone()
    }

    pub(in crate::actor) async fn close(self) -> Result<(), RuntimeError> {
        drop(self.tx);
        tokio::task::spawn_blocking(move || self.thread.join())
            .await
            .map_err(crate::actor::join_error)?
            .map_err(|_| std::io::Error::other("store owner panicked"))?;
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Port {
    tx: Weak<mpsc::Sender<Job>>,
    fence: CancellationToken,
    pub(in crate::actor) capture_limit: usize,
}

impl Port {
    pub(in crate::actor) async fn live(
        &self,
        turn: TurnId,
        tail: LiveTail,
    ) -> Result<(), RuntimeError> {
        self.dispatch(move |s| {
            s.publication.replace(turn, tail);
            Ok(())
        })
        .await
    }

    /// Reserve before copying a snapshot; a full queue can skip this update.
    pub(in crate::actor) fn try_live(
        &self,
        turn: TurnId,
        tail: &LiveTail,
    ) -> Result<(), RuntimeError> {
        let tx = self.sender()?;
        let permit = match tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(RuntimeError::Closed),
        };
        let tail = tail.clone();
        permit.send(Box::new(move |owner| {
            if let Ok(s) = owner {
                s.publication.progress(turn, tail);
            }
        }));
        Ok(())
    }

    fn sender(&self) -> Result<mpsc::Sender<Job>, RuntimeError> {
        if self.fence.is_cancelled() {
            return Err(ion_session::JournalError::Fenced.into());
        }
        self.tx
            .upgrade()
            .map(|tx| (*tx).clone())
            .ok_or(RuntimeError::Closed)
    }

    pub(in crate::actor) fn retain(&self) -> Option<Lease> {
        self.sender().ok().map(|tx| Lease { _sender: tx })
    }

    pub(in crate::actor) async fn call<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        self.dispatch(move |s| read(s)).await
    }

    async fn dispatch<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        self.enqueue(job)
            .await?
            .await
            .map_err(|_| RuntimeError::Closed)?
    }

    /// All writers, including nested tools and compaction, share the fence.
    /// Queue rejection is clean. After enqueue, losing the acknowledgement
    /// must not permit another decision against a possibly advanced journal.
    pub(in crate::actor) async fn commit<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        let fence = self.fence.clone();
        let ack = self
            .enqueue(move |owner| {
                let result = job(owner);
                if crate::actor::check_commit(&result).is_err() {
                    fence.cancel();
                }
                result
            })
            .await?;
        let guard = self.fence.clone().drop_guard();
        let result = ack.await.map_err(|_| {
            ion_session::JournalError::CommitUncertain("store lost commit acknowledgement".into())
        })?;
        guard.disarm();
        result
    }

    async fn enqueue<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T, RuntimeError>>, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.sender()?
            .send(Box::new(move |owner| {
                let _ = tx.send(owner.and_then(job));
            }))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        Ok(rx)
    }
}
