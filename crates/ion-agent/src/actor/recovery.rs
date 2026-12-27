use std::sync::Arc;

use ion_session::{Authority, ExecutionId};
use tokio_util::sync::CancellationToken;

use super::{
    Reply, SessionActor,
    drive::{Next, Work},
    reply,
};
use crate::{RuntimeError, Tool, ToolError};

pub(super) type Restored = Result<Vec<Arc<dyn Tool>>, ToolError>;

type ResumeReply = Reply<Option<crate::Run>>;

pub(super) struct Recovery {
    cancel: CancellationToken,
    target: ExecutionId,
    tx: ResumeReply,
}

impl SessionActor {
    pub(super) async fn passive_authority(&self) -> Result<Option<Authority>, RuntimeError> {
        Ok(self.owner.passive(&self.head().await?).cloned())
    }

    fn recovery_plan<'a>(
        &self,
        head: &'a ion_session::JournalHead,
        target: ExecutionId,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::turn::owner::Resume<'a>>, RuntimeError> {
        Ok(self.owner.recovery(
            head,
            target,
            cancel.is_cancelled(),
            self.work.restoring(),
            || self.profile.provider.available(),
        )?)
    }

    pub(super) async fn start_recovery(
        &mut self,
        target: ExecutionId,
        cancel: CancellationToken,
        tx: ResumeReply,
    ) -> Result<(), RuntimeError> {
        if cancel.is_cancelled() {
            return reply(tx, Err(RuntimeError::RecoveryCancelled));
        }
        let head = match self.head().await {
            Ok(head) => head,
            Err(err) => return reply(tx, Err(err)),
        };
        let plan = match self.recovery_plan(&head, target.clone(), &cancel) {
            Ok(Some(plan)) => plan,
            Ok(None) => return reply(tx, Ok(None)),
            Err(err) => return reply(tx, Err(err)),
        };
        if let Some(restorer) = self.profile.restorer.clone() {
            match plan.restore(&self.profile.model, || {
                restorer.supports_policy(&self.profile.policy)
            }) {
                Err(err) => return reply(tx, Err(err.into())),
                Ok(Some(names)) => {
                    self.cleanup_start = self.report.cleanup_errors.len();
                    self.work = Work::Restore {
                        cancel: cancel.clone(),
                        join: tokio::spawn(async move {
                            let out = restorer.restore(names, cancel.clone()).await;
                            Next::Restored(Recovery { cancel, target, tx }, out)
                        }),
                    };
                    return Ok(());
                }
                Ok(None) => {}
            }
        }
        let out = self.resume(plan, Vec::new(), &cancel).await;
        reply(tx, out)
    }

    pub(super) async fn finish_recovery(
        &mut self,
        job: Recovery,
        out: Restored,
    ) -> Result<(), RuntimeError> {
        let out = match out {
            Err(err @ ToolError::Cleanup(_)) => {
                self.report.cleanup_errors.push(err.to_string());
                Err(err.into())
            }
            _ if job.cancel.is_cancelled() => Err(RuntimeError::RecoveryCancelled),
            Err(err) => Err(err.into()),
            Ok(tools) => {
                async {
                    // Restore yielded to controls. Recheck custody and capabilities.
                    let head = self.head().await?;
                    let Some(plan) = self.recovery_plan(&head, job.target, &job.cancel)? else {
                        return Ok(None);
                    };
                    self.resume(plan, tools, &job.cancel).await
                }
                .await
            }
        };
        reply(job.tx, out)
    }

    async fn resume(
        &mut self,
        plan: crate::turn::owner::Resume<'_>,
        tools: Vec<Arc<dyn Tool>>,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::Run>, RuntimeError> {
        if cancel.is_cancelled() {
            return Err(RuntimeError::RecoveryCancelled);
        }
        let mut next = None;
        let (turn, step) = plan.step(
            || {
                let mut profile = self.prepare_tools();
                profile.tools = profile.tools.with_tools(tools, &self.profile.policy)?;
                let authority = self.profile.authority_with(&profile.tools);
                next = Some(profile);
                Ok::<_, RuntimeError>(authority)
            },
            self.profile.clock.now_wall(),
        )?;
        if cancel.is_cancelled() {
            return Err(RuntimeError::RecoveryCancelled);
        }
        self.apply(step, Some(cancel), next)
            .await?
            .require_applied()?;
        self.run_receipt(turn).map(Some)
    }
}
