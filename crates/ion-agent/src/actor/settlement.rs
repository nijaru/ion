use super::{ResultSlot, SessionActor, Settlement};
use crate::turn::lifecycle::{Change, Join, continuation};
use crate::{RuntimeError, ToolError};
use ion_session::{MachineError, TurnId};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub(super) struct Task {
    scheduled: Option<CancellationToken>,
    stop_error: Option<RuntimeError>,
    joined: watch::Sender<ResultSlot>,
    request: mpsc::Sender<super::Reply<bool>>,
    stop: Option<mpsc::Receiver<super::Reply<bool>>>,
}

pub(super) enum Stop {
    Scheduled,
    Requested(super::Reply<bool>),
}

pub(super) async fn stop_request(task: &mut Option<Task>) -> Option<Stop> {
    let task = task.as_mut()?;
    let rx = task.stop.as_mut()?;
    let Some(signal) = &task.scheduled else {
        return rx.recv().await.map(Stop::Requested);
    };
    tokio::select! {
        () = signal.cancelled() => Some(Stop::Scheduled),
        tx = rx.recv() => tx.map(Stop::Requested),
    }
}

impl Task {
    pub(super) fn close_stops(&mut self) {
        self.stop = None;
        self.scheduled = None;
    }

    pub(super) fn scheduled_result(&mut self, stopped: Result<bool, RuntimeError>) {
        self.scheduled = None;
        self.stop_error = stopped.err();
    }

    pub(super) fn finish(&mut self, result: Result<Arc<super::TurnSummary>, RuntimeError>) {
        self.close_stops();
        if self.joined.borrow().is_none() {
            let result = result.and_then(|end| self.stop_error.take().map_or(Ok(end), Err));
            self.joined.send_replace(Some(result));
        }
    }
}

impl SessionActor {
    pub(super) fn schedule_stop(&mut self, signal: CancellationToken) -> Result<(), RuntimeError> {
        let task = self
            .task
            .as_mut()
            .ok_or_else(|| MachineError::InvalidEvent("missing scheduled run".into()))?;
        task.scheduled = Some(signal);
        Ok(())
    }

    pub(super) fn unsettled_turn(&self) -> Option<TurnId> {
        self.owner.lifecycle.unsettled()
    }

    pub(super) fn run_receipt(&self, turn: TurnId) -> Result<crate::Run, RuntimeError> {
        let task = self
            .task
            .as_ref()
            .filter(|_| self.owner.lifecycle.unsettled() == Some(turn))
            .ok_or_else(|| MachineError::InvalidEvent("missing admitted run".into()))?;
        Ok(crate::Run::new(
            turn,
            task.joined.subscribe(),
            task.request.clone(),
        ))
    }

    pub(super) fn track(&mut self, change: Change) {
        let (ended, active) = match change {
            Change::Start(turn) => (None, Some(turn)),
            Change::Continue { ended, next } => (Some(ended), Some(next)),
            Change::End(summary) => (Some(summary), None),
        };
        self.cancel = active.map(|_| self.root.child_token());
        self.active.send_replace(active);
        let start = ended.is_none();
        if let Some(summary) = ended {
            let notice = crate::Notice::TurnSettled {
                turn: summary.turn,
                outcome: summary.outcome.clone(),
                rev: summary.rev,
                continuation: active,
            };
            self.settled.send_replace(Some(Ok(Arc::new(summary))));
            self.publish(notice);
            if active.is_none() {
                return;
            }
        }
        self.settled = watch::channel(None).0;
        // A continuation inherits its predecessor's cleanup, including when
        // an interrupt arrives after the next physical turn has begun.
        // Passive recovery can continue without an admitted task to inherit.
        if start || self.task.is_none() {
            self.cleanup_start = self.report.cleanup_errors.len();
            let (request, stop) = mpsc::channel(1);
            self.task = Some(Task {
                scheduled: None,
                stop_error: None,
                request,
                stop: Some(stop),
                joined: watch::channel(None).0,
            });
        }
    }

    // TurnEnded is observable before a final compaction or stop hook joins.
    // Only the actor's idle boundary can release a logical task waiter.
    pub(super) fn finish_task(&mut self) -> Result<(), RuntimeError> {
        let Some(task) = &mut self.task else {
            return Ok(());
        };
        let errors = &self.report.cleanup_errors[self.cleanup_start..];
        let join = if errors.is_empty() {
            Join::Clean
        } else {
            Join::CleanupFailed
        };
        let Some(release) = self.owner.lifecycle.idle(join) else {
            return Ok(());
        };
        let end = self.settled.borrow();
        let result = end
            .as_ref()
            .ok_or_else(|| MachineError::InvalidEvent("idle task without settlement".into()))?;
        self.follow_ups.release(release.allow_follow_ups);
        task.finish(if errors.is_empty() {
            result.clone()
        } else {
            Err(ToolError::Cleanup(errors.join("; ")).into())
        });
        Ok(())
    }

    pub(super) async fn wait(
        &self,
        mut turn: TurnId,
        logical: bool,
    ) -> Result<Settlement, RuntimeError> {
        loop {
            if logical
                && let Some(task) = &self.task
                && self.owner.lifecycle.contains(turn)
            {
                return Ok(task.joined.subscribe());
            }
            if !logical
                && let Some(Ok(sum)) = self.settled.borrow().as_ref()
                && sum.turn == turn
            {
                return Ok(self.settled.subscribe());
            }
            // Compact-and-continue commits the successor immediately after TurnEnded.
            let (summary, next) = self
                .store
                .call(move |s| {
                    let summary = s.summary(turn)?;
                    let next = if logical
                        && let Some(end) = &summary
                        && let Some(rec) = s.journal().records_from(end.rev, 1)?.first()
                    {
                        continuation(end, &rec.entry)
                    } else {
                        None
                    };
                    Ok((summary, next))
                })
                .await?;
            if let Some(next) = next {
                turn = next;
                continue;
            }
            if let Some(out) = summary {
                return Ok(watch::channel(Some(Ok(Arc::new(out)))).1);
            }
            let active = self.head().await?.active.as_ref().map(|a| a.turn);
            if active == Some(turn) {
                self.require_worker(turn)?;
                return Ok(self.settled.subscribe());
            }
            return Err(MachineError::StaleTurn {
                expected: turn,
                active,
            }
            .into());
        }
    }
}
