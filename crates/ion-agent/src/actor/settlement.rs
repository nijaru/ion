use super::{ResultSlot, SessionActor, Settlement};
use crate::turn::lifecycle::{Change, Join, Succession, continuation};
use crate::{RuntimeError, ToolError};
use ion_session::{MachineError, TurnId};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

pub(super) struct Task {
    pub(super) stop_pending: bool,
    stop_error: Option<RuntimeError>,
    joined: watch::Sender<ResultSlot>,
    request: mpsc::Sender<super::Reply<bool>>,
    stop: Option<mpsc::Receiver<super::Reply<bool>>>,
}

pub(super) enum Stop {
    Pending,
    Requested(super::Reply<bool>),
}

pub(super) async fn stop_request(task: &mut Option<Task>) -> Option<Stop> {
    let task = task.as_mut()?;
    if task.stop_pending {
        return Some(Stop::Pending);
    }
    task.stop.as_mut()?.recv().await.map(Stop::Requested)
}

impl Task {
    fn succeed(
        slot: &mut Option<Self>,
        succession: Succession,
        cleanup_start: &mut usize,
        errors: usize,
    ) {
        match succession {
            Succession::Inherit => {
                assert!(slot.is_some(), "continuation without run custody");
            }
            Succession::Acquire => {
                // A released task can still be present for late subscribers.
                *cleanup_start = errors;
                let (request, stop) = mpsc::channel(1);
                *slot = Some(Self {
                    stop_pending: false,
                    stop_error: None,
                    request,
                    stop: Some(stop),
                    joined: watch::channel(None).0,
                });
            }
        }
    }

    pub(super) fn close_stops(&mut self) {
        self.stop = None;
        self.stop_pending = false;
    }

    pub(super) fn pending_result(&mut self, stopped: Result<bool, RuntimeError>) {
        self.stop_pending = false;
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
        let fresh = matches!(change, Change::Start(_));
        let (ended, successor) = match change {
            Change::Start(turn) | Change::Resume(turn) => (None, Some((turn, Succession::Acquire))),
            Change::Continue {
                ended,
                next,
                succession,
            } => (Some(ended), Some((next, succession))),
            Change::End(summary) => (Some(summary), None),
        };
        self.cancel = successor.map(|_| crate::CancellationToken::new());
        if let Some((_, succession)) = successor {
            Task::succeed(
                &mut self.task,
                succession,
                &mut self.cleanup_start,
                self.report.cleanup_errors.len(),
            );
            if succession == Succession::Acquire {
                self.membership
                    .start(&self.id, self.profile.tools.receives_messages(), fresh);
            }
        } else {
            self.membership.leave();
        }
        if let Some(summary) = ended {
            let notice = crate::Notice::TurnSettled {
                turn: summary.turn,
                outcome: summary.outcome.clone(),
                rev: summary.rev,
                continuation: successor.map(|(turn, _)| turn),
            };
            self.settled.send_replace(Some(Ok(Arc::new(summary))));
            self.publish(notice);
        }
        if successor.is_some() {
            self.settled = watch::channel(None).0;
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
            // The actor already owns the active turn's completion channel.
            // Folding its unfinished output from disk cannot produce a summary.
            if !logical
                && (self.owner.lifecycle.current() == Some(turn)
                    || matches!(self.settled.borrow().as_ref(), Some(Ok(sum)) if sum.turn == turn))
            {
                return Ok(self.settled.subscribe());
            }
            // Compact-and-continue commits the successor immediately after TurnEnded.
            let (summary, next) = self
                .store
                .call(move |s| {
                    let Some(summary) = s.summary(turn)? else {
                        let active = s.journal().head()?.active.as_ref().map(|a| a.turn);
                        return Err(if active == Some(turn) {
                            RuntimeError::PassiveTurn(turn)
                        } else {
                            MachineError::StaleTurn {
                                expected: turn,
                                active,
                            }
                            .into()
                        });
                    };
                    let next = if logical
                        && let Some(rec) = s.journal().records_from(summary.rev, 1)?.first()
                    {
                        continuation(&summary, &rec.entry)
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
            return Ok(watch::channel(Some(Ok(Arc::new(summary)))).1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::lifecycle::Lifecycle;
    use ion_session::{Entry, PromptOrigin, Record, Seq, TurnOutcome, WallMs};

    #[test]
    fn passive_successor_replaces_released_task_and_cleanup_baseline() {
        let mut runs = Lifecycle::default();
        let start = |id, origin| Record {
            seq: Seq(id * 2),
            entry: Entry::TurnStarted {
                turn: TurnId(id),
                origin,
                key: None,
                input: ion_ai::Message {
                    role: ion_ai::Role::User,
                    parts: vec![],
                },
                wall_ms: WallMs(1),
            },
        };
        let end = |id| Record {
            seq: Seq(id * 2 + 1),
            entry: Entry::TurnEnded {
                turn: TurnId(id),
                outcome: TurnOutcome::Completed,
                wall_ms: WallMs(2),
            },
        };
        let mut slot = None;
        let mut baseline = 0;
        runs.committed(&[start(1, PromptOrigin::default())]);
        Task::succeed(&mut slot, Succession::Acquire, &mut baseline, 0);
        let old = slot.as_mut().unwrap();
        let joined = old.joined.subscribe();
        let stop = old.request.clone();
        runs.committed(&[end(1)]);
        runs.idle(Join::CleanupFailed).unwrap();
        old.finish(Err(ToolError::Cleanup("old".into()).into()));

        let changes = runs.committed(&[end(2), start(3, PromptOrigin::Continuation)]);
        let [Change::Continue { succession, .. }] = changes.as_slice() else {
            panic!("expected a passive successor");
        };
        Task::succeed(&mut slot, *succession, &mut baseline, 1);
        let new = slot.unwrap();
        assert_eq!(baseline, 1);
        assert!(joined.borrow().as_ref().unwrap().is_err());
        assert!(new.joined.borrow().is_none());
        assert!(stop.is_closed());
        assert!(!new.request.is_closed());
    }
}
