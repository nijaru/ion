use super::{Admission, CancellationToken, RuntimeError, SessionClient};
use crate::actor::command::{AdmissionGuard, InputTarget};
use ion_ai::Message;
use ion_session::{MachineError, RequestKey};
use tokio::sync::{Mutex, watch};

/// Waiting callers retain their own input. Only the FIFO head may attempt a
/// fresh admission. Rotating the generation also rejects callers not yet polled.
#[derive(Default)]
pub(crate) struct FollowUps {
    fifo: Mutex<()>,
    generation: watch::Sender<CancellationToken>,
}

impl FollowUps {
    pub(crate) fn release(&self, allowed: bool) {
        if allowed {
            // Wake the head without invalidating this generation's tickets.
            self.generation.send_modify(|_| {});
        } else {
            self.discard();
        }
    }

    fn discard(&self) {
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
        session: &'a SessionClient,
        _slot: tokio::sync::MutexGuard<'a, ()>,
        key: Option<RequestKey>,
        input: Message,
        cancel: CancellationToken,
    },
}

impl SessionClient {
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
                if let Some(key) = &key {
                    let receipt = || {
                        self.ask(|tx| super::Command::LookupSubmission {
                            key: key.clone(),
                            input: input.clone(),
                            tx,
                        })
                    };
                    if !cancel.is_cancelled()
                        && let Some(existing) = receipt().await?
                    {
                        return Ok(existing);
                    }
                    // A direct submission can claim the key after the first miss.
                    cancel.cancelled().await;
                    return receipt().await?.ok_or(RuntimeError::AdmissionCancelled);
                }
                cancel.cancelled().await;
                Err(RuntimeError::AdmissionCancelled)
            };
            let slot = tokio::select! {
                biased;
                () = self.tx.closed() => return FollowUp(Ready::Recorded(Err(self.closed()))),
                head = self.follow_ups.fifo.lock() => head,
                out = lookup => return FollowUp(Ready::Recorded(out)),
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
        // Subscribe before handoff: release can race the busy reply.
        let mut release = session.follow_ups.generation.subscribe();
        loop {
            // Once handed off, await the actor even if cancellation races commit.
            match session
                .admit(
                    InputTarget::Fresh,
                    key.clone(),
                    input.clone(),
                    Some(AdmissionGuard::BeforeCommit(cancel.clone())),
                )
                .await
            {
                Err(RuntimeError::Machine(MachineError::TurnActive(_))) => {
                    tokio::select! {
                        biased;
                        // A busy reply can also predate a receipt. The cancelled
                        // guard lets the actor resolve the key but forbids new work.
                        () = cancel.cancelled() => {
                            if key.is_none() {
                                return Err(RuntimeError::AdmissionCancelled);
                            }
                        },
                        () = session.tx.closed() => return Err(session.closed()),
                        _ = release.changed() => {}
                    }
                }
                out => return out,
            }
        }
    }
}
