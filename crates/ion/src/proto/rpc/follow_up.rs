use std::{future::pending, io, sync::Arc};

use ion_agent::{Admission, RuntimeError, Session};
use ion_ai::Message;
use ion_session::{MachineError, RequestKey, TurnOutcome};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use super::requests::{admitted, reply};
use crate::proto::ProtoError;

#[derive(Clone, Default)]
pub(super) struct Queue {
    fifo: Arc<Mutex<()>>,
    cancel: CancellationToken,
}

impl Queue {
    pub(super) fn interrupt(&mut self) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
    }

    pub(super) async fn send(
        self,
        session: &Session,
        tx: &mpsc::Sender<Vec<u8>>,
        id: Option<String>,
        key: Option<RequestKey>,
        msg: Message,
    ) -> Result<(), ProtoError> {
        let Self { fifo, cancel } = self;
        // A retry may bypass the FIFO only if the actor confirms a receipt.
        let lookup = async {
            if let Some(key) = &key {
                let probe = CancellationToken::new();
                probe.cancel();
                match session
                    .submit_guarded(Some(key.clone()), msg.clone(), probe)
                    .await
                {
                    Err(RuntimeError::AdmissionCancelled) => (),
                    out => return out,
                }
            }
            pending().await
        };
        enum Next<'a> {
            Head(tokio::sync::MutexGuard<'a, ()>),
            Done(Result<Admission, RuntimeError>),
        }
        let next = tokio::select! {
            biased;
            head = fifo.lock() => Next::Head(head),
            out = lookup => Next::Done(out),
            () = cancel.cancelled() => Next::Done(Err(RuntimeError::AdmissionCancelled)),
        };
        let slot = tx
            .reserve()
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let out = match next {
            Next::Head(_head) => admit_next(session, key, msg, cancel).await,
            Next::Done(out) => out,
        };
        slot.send(reply(id, out.map(admitted).map_err(Into::into))?);
        Ok(())
    }
}

async fn admit_next(
    session: &Session,
    key: Option<RequestKey>,
    msg: Message,
    cancel: CancellationToken,
) -> Result<Admission, RuntimeError> {
    loop {
        // Once handed to the actor, await its authoritative admission result even on stop.
        match session
            .submit_guarded(key.clone(), msg.clone(), cancel.clone())
            .await
        {
            Err(RuntimeError::Machine(MachineError::TurnActive(turn))) => {
                let summary = tokio::select! {
                    () = cancel.cancelled() => return Err(RuntimeError::AdmissionCancelled),
                    out = session.wait_task(turn) => out?,
                };
                if summary.outcome == TurnOutcome::Stopped {
                    return Err(RuntimeError::AdmissionCancelled);
                }
            }
            out => return out,
        }
    }
}
