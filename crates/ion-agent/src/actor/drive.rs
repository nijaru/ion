use ion_session::{AttemptId, CommitPlan, Entry, MachineError, TurnId};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    SessionActor,
    batch::Batch,
    execution::{Call, ToolDone},
};
use crate::RuntimeError;

pub(super) enum Work {
    Idle,
    Batch(Batch),
    Request(TurnId, AttemptId, Option<String>),
    Compact(JoinHandle<Next>),
    Restore {
        cancel: CancellationToken,
        join: JoinHandle<Next>,
    },
    Tools {
        results: mpsc::Receiver<(Call, ToolDone)>,
        join: JoinHandle<Next>,
    },
}

pub(super) enum Next {
    Batch(Batch),
    Request(TurnId, AttemptId, Option<String>),
    Compacted(Box<super::compact::Compacted>),
    Restored(super::recovery::Recovery, super::recovery::Restored),
    Tool(Box<Result<(Call, ToolDone), MachineError>>),
}

impl Work {
    pub fn idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
    pub fn compacting(&self) -> bool {
        matches!(self, Self::Compact(_))
    }
    pub fn restoring(&self) -> bool {
        matches!(self, Self::Restore { .. })
    }

    pub async fn next(&mut self, hook_running: bool) -> Result<Next, RuntimeError> {
        let join = match self {
            Self::Idle => return std::future::pending().await,
            Self::Batch(_) | Self::Request(..) if hook_running => {
                return std::future::pending().await;
            }
            Self::Batch(_) => {
                let Self::Batch(batch) = std::mem::replace(self, Self::Idle) else {
                    unreachable!()
                };
                return Ok(Next::Batch(batch));
            }
            Self::Request(turn, attempt, instructions) => {
                let request = Next::Request(*turn, *attempt, instructions.take());
                *self = Self::Idle;
                return Ok(request);
            }
            Self::Compact(join) | Self::Restore { join, .. } => join,
            Self::Tools { results, join } => {
                // The worker drops its sender before it joins. Drain in order even
                // when the join is already ready, without racing two select arms.
                if let Some(result) = results.recv().await {
                    return Ok(Next::Tool(Box::new(Ok(result))));
                }
                join
            }
        };
        if hook_running {
            return std::future::pending().await;
        }
        let out = join.await;
        *self = Self::Idle;
        out.map_err(super::join_error)
    }

    pub async fn shutdown(self) {
        let join = match self {
            Self::Idle | Self::Batch(_) | Self::Request(..) => return,
            Self::Compact(join) => join,
            Self::Restore { cancel, join } => {
                cancel.cancel();
                join
            }
            Self::Tools { results, join } => {
                drop(results);
                join
            }
        };
        let _ = join.await;
    }
}

impl SessionActor {
    pub(super) async fn activate_for_request(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
    ) -> Result<(), RuntimeError> {
        let next = self.prepare_tools();
        if next.staged.is_some() {
            let authority = self.profile.authority_with(&next.tools);
            self.store
                .commit(move |s| {
                    let head = s.journal().head()?;
                    s.commit(CommitPlan {
                        expected_rev: head.rev,
                        entries: vec![Entry::AuthorityUpdated {
                            turn,
                            attempt,
                            authority,
                        }],
                    })?;
                    Ok(())
                })
                .await?;
            self.install(next);
        }
        Ok(())
    }

    pub(super) fn signal_stop(&mut self, turn: TurnId) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        let p = self.profile.clone();
        self.stop_hook = Some(tokio::spawn(async move {
            timeout(Duration::from_secs(2), p.hooks.on_stop(turn))
                .await
                .map_err(|_| crate::HookError("stop hook timed out".into()))?
        }));
    }

    pub(super) fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}

#[test]
fn ready_batch_survives_stop_hook_wait_and_transfers_once() {
    use futures_util::FutureExt;

    let mut work = Work::Batch(Batch::new(
        [],
        crate::turn::Admission::Recorded,
        crate::turn::Room::new(1),
    ));
    assert!(work.next(true).now_or_never().is_none());
    assert!(matches!(
        work.next(false).now_or_never(),
        Some(Ok(Next::Batch(_)))
    ));
    assert!(work.idle());
}
