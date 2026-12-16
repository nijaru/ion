use super::{Admission, CancellationToken, Message, RequestKey, RuntimeError, Session};
use ion_session::{MachineError, TurnOutcome};
use tokio::sync::{Mutex, watch};

/// Waiting callers retain their own input. Only the FIFO head may attempt a
/// fresh admission. Rotating the generation also rejects callers not yet polled.
#[derive(Default)]
pub(crate) struct FollowUps {
    fifo: Mutex<()>,
    generation: watch::Sender<CancellationToken>,
}

impl FollowUps {
    pub(crate) fn discard(&self) {
        self.generation
            .send_replace(CancellationToken::new())
            .cancel();
    }
}

/// The next follow-up in line, or an already recorded result. A transport
/// can reserve reply capacity here without letting queued input block status.
#[must_use = "dropping the ticket withdraws unadmitted input"]
pub struct FollowUp<'a>(Ready<'a>);

enum Ready<'a> {
    Recorded(Result<Admission, RuntimeError>),
    Head {
        session: &'a Session,
        _slot: tokio::sync::MutexGuard<'a, ()>,
        key: Option<RequestKey>,
        input: Message,
        cancel: CancellationToken,
    },
}

impl Session {
    /// Queue a separate run behind successful work. Dropping before handoff
    /// withdraws the input; after handoff use a request key to reconcile it.
    pub fn follow_up(
        &self,
        input: Message,
    ) -> impl Future<Output = Result<super::Run, RuntimeError>> + Send + '_ {
        let admission = self.enqueue_follow_up(None, input);
        async move { admission.await.admit().await?.into_run() }
    }

    /// A retry of an accepted key returns its receipt without waiting in line.
    pub fn enqueue_follow_up(
        &self,
        key: Option<RequestKey>,
        input: Message,
    ) -> impl Future<Output = FollowUp<'_>> + Send + '_ {
        let cancel = self.follow_ups.generation.borrow().clone();
        async move {
            // A retry may bypass the FIFO only for an existing journal receipt.
            let lookup = async {
                if key.is_some() {
                    let probe = CancellationToken::new();
                    probe.cancel();
                    match self.submit_guarded(key.clone(), input.clone(), probe).await {
                        Err(RuntimeError::AdmissionCancelled) => (),
                        out => return out,
                    }
                }
                std::future::pending().await
            };
            let slot = tokio::select! {
                biased;
                head = self.follow_ups.fifo.lock() => head,
                out = lookup => return FollowUp(Ready::Recorded(out)),
                () = cancel.cancelled() => return FollowUp(Ready::Recorded(Err(RuntimeError::AdmissionCancelled))),
            };
            FollowUp(Ready::Head {
                session: self,
                _slot: slot,
                key,
                input,
                cancel,
            })
        }
    }

    /// Withdraw pending follow-ups without stopping an already admitted run.
    pub fn cancel_follow_ups(&self) {
        self.follow_ups.discard();
    }
}

impl FollowUp<'_> {
    pub async fn admit(self) -> Result<Admission, RuntimeError> {
        let (session, _slot, key, input, cancel) = match self.0 {
            Ready::Recorded(out) => return out,
            Ready::Head {
                session,
                _slot,
                key,
                input,
                cancel,
            } => (session, _slot, key, input, cancel),
        };
        loop {
            // Once handed off, await the actor even if cancellation races commit.
            match session
                .submit_guarded(key.clone(), input.clone(), cancel.clone())
                .await
            {
                Err(RuntimeError::Machine(MachineError::TurnActive(turn))) => {
                    let end = tokio::select! {
                        () = cancel.cancelled() => return Err(RuntimeError::AdmissionCancelled),
                        out = session.wait_task(turn) => out?,
                    };
                    if end.outcome != TurnOutcome::Completed {
                        return Err(RuntimeError::AdmissionCancelled);
                    }
                }
                out => return out,
            }
        }
    }
}
