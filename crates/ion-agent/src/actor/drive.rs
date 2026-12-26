use ion_session::{AttemptId, CommitPlan, Entry, MachineError, TurnId};
use std::time::Duration;
use tokio::{
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{
    SessionActor,
    execution::{Call, ToolDone},
};
use crate::RuntimeError;

pub(super) enum Work {
    Idle,
    Compact(JoinHandle<Next>),
    Restore {
        cancel: CancellationToken,
        join: JoinHandle<Next>,
    },
    Tools {
        jobs: JoinSet<(Call, ToolDone)>,
        updates: super::progress::Updates,
    },
}

pub(super) enum Next {
    Ready,
    Compacted(Box<super::compact::Compacted>),
    Restored(super::recovery::Recovery, super::recovery::Restored),
    Tool(Box<(Call, ToolDone)>),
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
            Self::Compact(join) | Self::Restore { join, .. } if !hook_running => join,
            // The last completion may advance the turn. Join the stop hook
            // first so that cleanup belongs to this task, not its successor.
            Self::Tools { jobs, updates } if !hook_running || jobs.len() > 1 => {
                let result = updates
                    .until(jobs.join_next())
                    .await
                    .ok_or_else(|| MachineError::InvalidEvent("empty tool group".into()))?
                    .map_err(super::join_error)?;
                if jobs.is_empty() {
                    *self = Self::Idle;
                }
                return Ok(Next::Tool(Box::new(result)));
            }
            _ => return std::future::pending().await,
        };
        let out = join.await;
        *self = Self::Idle;
        out.map_err(super::join_error)
    }

    pub async fn shutdown(self, cleanup: &mut Vec<String>) {
        let join = match self {
            Self::Idle => return,
            Self::Compact(join) => join,
            Self::Restore { cancel, join } => {
                cancel.cancel();
                join
            }
            Self::Tools { mut jobs, .. } => {
                // The actor cancelled the group. Dropping JoinSet aborts tasks
                // instead of letting each one reap its subprocesses.
                while let Some(res) = jobs.join_next().await {
                    match res {
                        Ok((_, done)) => cleanup.extend(done.cleanup),
                        Err(err) => cleanup.push(err.to_string()),
                    }
                }
                return;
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
                    s.commit(CommitPlan::new(
                        &head,
                        vec![Entry::AuthorityUpdated {
                            turn,
                            attempt,
                            authority,
                        }],
                    ))?;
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
