use ion_session::{AttemptId, CommitPlan, Effect, Entry, MachineError, TurnId};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    SessionActor,
    batch::Room,
    control::Inbox,
    execution::{Call, ToolDone},
};
use crate::RuntimeError;

pub(super) enum Work {
    Idle,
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

pub(super) struct Approved(pub(super) Room);

impl Approved {
    pub fn room(self) -> Room {
        self.0
    }
}

pub(super) enum Next {
    Dispatch,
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
            Self::Request(..) if hook_running => return std::future::pending().await,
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
            Self::Idle | Self::Request(..) => return,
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
                .call(move |s| {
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

    pub(super) async fn effect(
        &mut self,
        eff: Effect,
        approved: &mut Option<Approved>,
    ) -> Result<(), RuntimeError> {
        match eff {
            Effect::Compact {
                instructions,
                continuation,
            } => {
                self.requested_compaction(instructions, continuation)
                    .await?;
            }
            Effect::CallModel { turn, attempt } => {
                self.work = Work::Request(turn, attempt, None);
            }
            Effect::RunTools {
                calls, operator, ..
            } => {
                self.start_batch(calls, operator, approved.take()).await?;
            }
            Effect::CancelActive { turn } => {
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
        }
        Ok(())
    }

    // Commands and journal transitions schedule work, never recursively drive it.
    // Each tool observation commits before the next group or model step starts.
    pub(super) async fn drive(
        &mut self,
        rx: &mut mpsc::Receiver<super::Command>,
        urgent: &mut mpsc::Receiver<super::Control>,
    ) -> Result<(), RuntimeError> {
        let mut inbox = Inbox::new(rx, urgent);
        while let Some(next) = self.next_work(&mut inbox).await? {
            match next {
                Next::Request(turn, attempt, instructions) => {
                    self.run_step(&mut inbox, turn, attempt, instructions)
                        .await?;
                }
                Next::Dispatch => self.dispatch().await?,
                Next::Tool(result) => {
                    let (call, done) = (*result)?;
                    self.complete_tool(call, done).await?;
                }
                Next::Compacted(out) => {
                    self.finish_compaction(*out).await?;
                }
                Next::Restored(job, out) => self.finish_recovery(job, out).await?,
            }
        }
        Ok(())
    }

    pub(super) async fn complete_tool(
        &mut self,
        call: Call,
        done: ToolDone,
    ) -> Result<(), RuntimeError> {
        if let Some(err) = self.terminal.borrow().clone() {
            return Err(err);
        }
        // A panicked tool is an ordinary Unknown observation: its effects
        // were joined in run_scoped, so committing it preserves sibling
        // outcomes instead of failing the actor mid-batch.
        let ev = self
            .batch
            .as_mut()
            .ok_or(MachineError::NoActiveTurn)?
            .room
            .seal_observation(
                &self.store.port(),
                &self.profile,
                call,
                done,
                &mut self.report.cleanup_errors,
            )
            .await?;
        if self.work.idle() && !self.has_calls() {
            self.batch = None;
        }
        self.advance(ev, None).await
    }

    pub(super) fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}
