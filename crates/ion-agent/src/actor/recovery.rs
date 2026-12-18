use std::sync::Arc;

use ion_session::{Authority, Event, ExecutionId, MachineError, TurnMachine};
use tokio_util::sync::CancellationToken;

use super::{
    Reply, SessionActor,
    drive::{Next, Work},
    reply,
};
use crate::{RuntimeError, Tool, ToolError};

pub(super) type Restored = Result<Vec<Arc<dyn Tool>>, ToolError>;

pub(super) struct Recovery {
    cancel: CancellationToken,
    target: ExecutionId,
    tx: Reply<Option<crate::Run>>,
}

impl SessionActor {
    pub(super) async fn passive_authority(
        &self,
        target: Option<&ExecutionId>,
    ) -> Result<Option<Authority>, RuntimeError> {
        if self.has_active_worker() {
            return Ok(None);
        }
        let head = self.head().await?;
        let Some(active) = head.active.as_ref().filter(|a| !a.is_operator()) else {
            return Ok(None);
        };
        if let Some(target) = target {
            target.check(&head)?;
            self.require_model()?;
        }
        Ok(active.authority().cloned())
    }

    pub(super) async fn start_recovery(
        &mut self,
        target: ExecutionId,
        cancel: CancellationToken,
        tx: Reply<Option<crate::Run>>,
    ) -> Result<(), RuntimeError> {
        if cancel.is_cancelled() {
            return reply(tx, Err(RuntimeError::RecoveryCancelled));
        }
        if self.work.restoring() {
            return reply(tx, Err(RuntimeError::RecoveryInProgress));
        }
        let restore = async {
            let Some(restorer) = self.profile.restorer.clone() else {
                return Ok(None);
            };
            let Some(auth) = self.passive_authority(Some(&target)).await? else {
                return Ok(None);
            };
            if auth.model() != &self.profile.model
                || !restorer.supports_policy(&self.profile.policy)
            {
                return Err(MachineError::AuthorityMismatch.into());
            }
            let names = auth.tools().iter().map(|t| t.name.clone()).collect();
            Ok(Some((restorer, names)))
        }
        .await;
        match restore {
            Ok(Some((restorer, names))) => {
                self.cleanup_start = self.report.cleanup_errors.len();
                self.work = Work::Restore {
                    cancel: cancel.clone(),
                    join: tokio::spawn(async move {
                        let out = restorer.restore(names, cancel.clone()).await;
                        Next::Restored(Recovery { cancel, target, tx }, out)
                    }),
                };
                Ok(())
            }
            Ok(None) => reply(tx, self.resume(target, Vec::new(), &cancel).await),
            Err(err) => reply(tx, Err(err)),
        }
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
            Ok(tools) => self.resume(job.target, tools, &job.cancel).await,
        };
        reply(job.tx, out)
    }

    async fn resume(
        &mut self,
        target: ExecutionId,
        tools: Vec<Arc<dyn Tool>>,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::Run>, RuntimeError> {
        let head = self.head().await?;
        if cancel.is_cancelled() {
            return Err(RuntimeError::RecoveryCancelled);
        }
        let Some(a) = &head.active else {
            return Ok(None);
        };
        if self.cancel.is_some() {
            return Err(MachineError::TurnActive(a.turn).into());
        }
        let turn = a.turn;
        let (authority, next) = if a.is_operator() {
            // Recovery observes lost custody; it cannot dispatch an operator command.
            (
                a.authority()
                    .cloned()
                    .ok_or(MachineError::AuthorityMismatch)?,
                None,
            )
        } else {
            target.check(&head)?;
            self.require_model()?;
            let mut next = self.prepare_tools();
            for tool in tools {
                next.tools = next.tools.with_tool(tool, &self.profile.policy)?;
            }
            (self.profile.authority_with(&next.tools), Some(next))
        };
        let ev = Event::Resume {
            target,
            authority,
            wall_ms: self.profile.clock.now_wall(),
        };
        let step = TurnMachine::step(&head, None, ev)?;
        if cancel.is_cancelled() {
            return Err(RuntimeError::RecoveryCancelled);
        }
        self.apply(step, Some(cancel), next).await?;
        self.run_receipt(turn).map(Some)
    }
}
