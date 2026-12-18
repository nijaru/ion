use ion_ai::{ContentPart, Message, Role};
use ion_session::{ExecutionId, KeyReceipt, MachineError, RequestKey, TurnId};
use std::path::PathBuf;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{Admission, Command, command::AdmissionReply, store::Port};
use crate::{Notice, Observer, Record, Runtime, RuntimeError, Seq, Session, TurnSummary};

pub enum Input {
    Prompt {
        key: Option<RequestKey>,
        message: Message,
    },
    Recover(ExecutionId),
}

impl Input {
    pub fn text(text: impl Into<String>) -> Self {
        Self::prompt(text, None)
    }

    pub fn prompt(text: impl Into<String>, key: Option<RequestKey>) -> Self {
        Self::Prompt {
            key,
            message: Message {
                role: Role::User,
                parts: vec![ContentPart::Text(text.into())],
            },
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Finished(TurnSummary),
    Existing(KeyReceipt),
}

/// Single-owner task interface over the same session used by headless and interactive clients.
/// Use join for settlement; a physical turn end may have a continuation.
pub struct Agent {
    pending: Option<Ticket>,
    session: Session,
}

/// A disposable cursor. Catch-up and broadcast overlap; only the journal
/// advances the cursor. A slow reader never stalls dispatch or owns a lease.
pub struct Feed {
    port: Port,
    observer: Observer,
    error: watch::Receiver<Option<RuntimeError>>,
    after: Seq,
    replay: bool,
    page: std::collections::VecDeque<Record>,
}

fn closed(error: &watch::Receiver<Option<RuntimeError>>) -> RuntimeError {
    error.borrow().clone().unwrap_or(RuntimeError::Closed)
}

impl Feed {
    pub fn revision(&self) -> Seq {
        self.after
    }

    pub async fn next(&mut self) -> Result<Notice, RuntimeError> {
        loop {
            if let Some(rec) = self.page.pop_front() {
                self.after = rec.seq;
                return Ok(Notice::Committed(rec));
            }
            if self.replay {
                const PAGE: usize = 32;
                let after = self.after;
                self.page = self
                    .port
                    .call(move |s| Ok(s.journal().public_page(after, PAGE)?.into()))
                    .await
                    .map_err(|err| match err {
                        RuntimeError::Closed => closed(&self.error),
                        other => other,
                    })?;
                // We subscribed before reading, so commits after a short page are on the observer.
                self.replay = self.page.len() == PAGE;
                if !self.page.is_empty() {
                    continue;
                }
            }
            match self
                .observer
                .recv()
                .await
                .ok_or_else(|| closed(&self.error))?
            {
                Notice::Lagged { .. } => self.replay = true,
                Notice::Committed(rec) if rec.seq <= self.after => {}
                Notice::Committed(rec) if rec.seq.0 == self.after.0.saturating_add(1) => {
                    self.after = rec.seq;
                    return Ok(Notice::Committed(rec));
                }
                Notice::Committed(_) => self.replay = true,
                Notice::Live { rev, .. } if rev != self.after => {}
                note => return Ok(note),
            }
        }
    }
}

// The actor publishes admission once. A cancelled join can read the same
// receipt again, even if the actor has already finished this run.
struct Ticket {
    stop: CancellationToken,
    admission: super::Settlement<Admission>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Agent {
    pub async fn memory(runtime: &Runtime) -> Result<Self, RuntimeError> {
        Self::open(runtime, runtime.open_memory().await?).await
    }

    pub async fn saved(runtime: &Runtime, path: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        Self::open(runtime, runtime.open_or_create(path.into()).await?).await
    }

    pub async fn existing(
        runtime: &Runtime,
        path: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        Self::open(runtime, runtime.open_existing(path.into()).await?).await
    }

    async fn open(runtime: &Runtime, session: Session) -> Result<Self, RuntimeError> {
        if session.history_path().is_some() {
            let workspace = session.reopen_state().await?.workspace;
            if workspace.as_deref().map(std::path::Path::new) != Some(runtime.profile().cwd()) {
                session.close().await?;
                return Err(RuntimeError::InvalidConfig(
                    "saved session belongs to another or unknown workspace".into(),
                ));
            }
        }
        Ok(Self {
            session,
            pending: None,
        })
    }

    pub fn follow(&self, after: Seq) -> Feed {
        self.session.follow(after)
    }

    pub async fn revision(&self) -> Result<Seq, RuntimeError> {
        Ok(self.session.status().await?.0)
    }

    pub async fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, RuntimeError> {
        self.session.page(after, limit.min(256)).await
    }

    pub async fn recovery(&self) -> Result<Option<ExecutionId>, RuntimeError> {
        if self.pending.is_some() {
            return Ok(None);
        }
        self.session.recovery().await
    }

    /// Queue work without waiting for admission. A full inbox rejects the schedule.
    /// Only a committed record or a receipt proves admission.
    pub fn start(&mut self, input: Input) -> Result<(), RuntimeError> {
        if self.pending.is_some() {
            return Err(RuntimeError::InvalidConfig(
                "join the previous task first".into(),
            ));
        }
        let stop = CancellationToken::new();
        let (tx, admission) = watch::channel(None);
        let command = match input {
            Input::Prompt { key, message } => Command::Input {
                target: None,
                guard: Some(stop.clone()),
                key,
                input: message,
                tx: AdmissionReply::Scheduled {
                    stop: stop.clone(),
                    tx,
                },
            },
            Input::Recover(target) => Command::Resume {
                target,
                cancel: stop.child_token(),
                tx: AdmissionReply::Scheduled {
                    stop: stop.clone(),
                    tx,
                },
            },
        };
        self.session.tx.try_send(command).map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Closed(_) => closed(&self.session.error),
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                RuntimeError::InvalidConfig("session command queue full".into())
            }
        })?;
        self.pending = Some(Ticket { stop, admission });
        Ok(())
    }

    /// A target for steering, not evidence that the task has settled.
    pub fn active_turn(&self) -> Option<TurnId> {
        let task = self.pending.as_ref()?;
        if task.stop.is_cancelled() {
            return None;
        }
        *self.session.active.borrow()
    }

    /// Targets the observed physical turn, never a later prompt or continuation.
    /// Keep the key if the caller may abandon the acknowledgement.
    pub fn steer(
        &self,
        turn: TurnId,
        key: Option<RequestKey>,
        text: &str,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send + use<> {
        let tx = self.session.tx.downgrade();
        let error = self.session.error.clone();
        // An unpolled future must never acquire a target in a later task.
        // A cancelled guard still permits lookup of an existing receipt.
        let guard = match &self.pending {
            Some(task) if self.active_turn() == Some(turn) => task.stop.clone(),
            _ => {
                let guard = CancellationToken::new();
                guard.cancel();
                guard
            }
        };
        let input = Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text.into())],
        };
        async move {
            let (reply, rx) = oneshot::channel();
            tx.upgrade()
                .ok_or_else(|| closed(&error))?
                .send(Command::Input {
                    target: Some(turn),
                    guard: Some(guard),
                    key,
                    input,
                    tx: AdmissionReply::Direct(reply),
                })
                .await
                .map_err(|_| closed(&error))?;
            rx.await.map_err(|_| closed(&error))??;
            Ok(())
        }
    }

    pub fn stop(&self) {
        if let Some(task) = &self.pending {
            task.stop.cancel();
        }
    }

    /// Cancellation-safe: losing a select race never loses the result or stops work.
    pub async fn join(&mut self) -> Result<Outcome, RuntimeError> {
        let ticket = self.pending.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let result = match self.session.settle(ticket.admission.clone()).await {
            Ok(Admission::Existing { receipt, .. }) => Ok(Outcome::Existing(receipt)),
            Ok(Admission::Started(run)) => run.wait().await.map(Outcome::Finished),
            Ok(Admission::Steered(_)) => {
                Err(MachineError::InvalidEvent("unexpected steering receipt".into()).into())
            }
            Err(err) => Err(err),
        };
        self.pending = None;
        result
    }

    pub async fn prompt(&mut self, text: impl Into<String>) -> Result<TurnSummary, RuntimeError> {
        self.start(Input::text(text))?;
        match self.join().await? {
            Outcome::Finished(end) => Ok(end),
            Outcome::Existing(_) => {
                Err(MachineError::InvalidEvent("unkeyed prompt returned a receipt".into()).into())
            }
        }
    }

    /// Transfer custody to a session client without reopening the journal.
    /// An outstanding task remains owned by the returned agent on refusal.
    pub fn into_session(self) -> Result<Session, Box<Self>> {
        if self.pending.is_some() {
            return Err(Box::new(self));
        }
        Ok(self.session)
    }

    pub async fn close(mut self) -> Result<(), RuntimeError> {
        let result = if self.pending.is_some() {
            self.stop();
            self.join().await.map(drop)
        } else {
            Ok(())
        };
        self.session.close().await?;
        result
    }
}

impl Session {
    pub fn follow(&self, after: Seq) -> Feed {
        Feed {
            port: self.port.clone(),
            observer: self.observe(),
            error: self.error.clone(),
            after,
            replay: true,
            page: Default::default(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{ModelId, ModelProvider, ModelRef, ProviderId, StreamFuture};
    use ion_session::{Entry, TurnOutcome};

    #[tokio::test]
    async fn stop_after_admission_check_preserves_receipt_and_records_stop() {
        struct Cancel(CancellationToken);
        impl ModelProvider for Cancel {
            fn available(&self) -> bool {
                // Admission has checked the guard but has not committed the prompt yet.
                self.0.cancel();
                true
            }

            fn stream(&self, _: ion_ai::Request) -> StreamFuture<'_> {
                panic!("stopped prompt reached provider")
            }
        }
        let guard = CancellationToken::new();
        let model = ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        };
        let rt = Runtime::builder(Cancel(guard.clone()), model)
            .build()
            .unwrap();
        let session = rt.open_memory().await.unwrap();
        let message = Message {
            role: Role::User,
            parts: vec![ContentPart::Text("stop".into())],
        };
        let key = RequestKey("stop".into());
        let turn = session
            .admit(None, Some(key.clone()), message.clone(), Some(guard))
            .await
            .unwrap()
            .turn();
        assert_eq!(
            session.wait_task(turn).await.unwrap().outcome,
            TurnOutcome::Stopped
        );
        assert!(matches!(
            session.submit_keyed(key, message).await.unwrap(),
            Admission::Existing { receipt, status: crate::ReceiptStatus::Settled(TurnOutcome::Stopped) } if receipt.turn == turn
        ));
        let records = session.page(Seq(0), 16).await.unwrap();
        assert!(
            records
                .iter()
                .any(|r| matches!(r.entry, Entry::TurnStopRequested { turn: t, .. } if t == turn))
        );
        session.close().await.unwrap();
    }
}
