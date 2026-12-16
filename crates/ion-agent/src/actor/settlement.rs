use super::{ResultSlot, SessionActor, Settlement};
use crate::{RuntimeError, ToolError};
use ion_ai::Usage;
use ion_session::{Entry, MachineError, PromptOrigin, Record, TurnId};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

#[derive(Default)]
pub(super) struct Output {
    text: String,
    usage: Usage,
}

impl Output {
    pub fn push(&mut self, rec: &Record) -> Option<super::TurnSummary> {
        match &rec.entry {
            Entry::AssistantCommitted { msg, usage, .. } => {
                self.text
                    .extend(msg.parts.iter().filter_map(ion_ai::ContentPart::text));
                if let Some(u) = usage {
                    let total = &mut self.usage;
                    total.input = total.input.saturating_add(u.input);
                    total.output = total.output.saturating_add(u.output);
                    total.cache_read = total.cache_read.saturating_add(u.cache_read);
                    total.cache_write = total.cache_write.saturating_add(u.cache_write);
                }
                None
            }
            Entry::TurnEnded { turn, outcome, .. } => Some(super::TurnSummary {
                turn: *turn,
                rev: rec.seq,
                outcome: outcome.clone(),
                text: std::mem::take(&mut self.text),
                usage: std::mem::take(&mut self.usage),
            }),
            _ => None,
        }
    }
}

pub(super) struct Task {
    first: TurnId,
    last: TurnId,
    cleanup: usize,
    joined: watch::Sender<ResultSlot>,
    request: mpsc::Sender<super::Reply<bool>>,
    pub(super) stop: Option<mpsc::Receiver<super::Reply<bool>>>,
}

pub(super) async fn stop_request(task: &mut Option<Task>) -> Option<super::Reply<bool>> {
    match task.as_mut()?.stop.as_mut() {
        Some(rx) => rx.recv().await,
        None => None,
    }
}

impl Task {
    pub(super) fn finish(&mut self, result: Result<Arc<super::TurnSummary>, RuntimeError>) {
        self.stop = None;
        if self.joined.borrow().is_none() {
            self.joined.send_replace(Some(result));
        }
    }
}

impl SessionActor {
    pub(super) fn unsettled_turn(&self) -> Option<TurnId> {
        self.task
            .as_ref()
            .filter(|t| t.joined.borrow().is_none())
            .map(|t| t.first)
    }

    pub(super) fn run_receipt(&self, turn: TurnId) -> Result<crate::Run, RuntimeError> {
        let task = self
            .task
            .as_ref()
            .filter(|task| task.first == turn)
            .ok_or_else(|| MachineError::InvalidEvent("missing admitted run".into()))?;
        Ok(crate::Run::new(
            turn,
            task.joined.subscribe(),
            task.request.clone(),
        ))
    }

    pub(super) fn track(&mut self, entry: &Entry) {
        let turn = match *entry {
            Entry::TurnStarted { turn, .. }
            | Entry::TurnResumed {
                turn,
                generation: 2..,
                ..
            }
            | Entry::OperatorStarted { turn, .. } => turn,
            Entry::TurnEnded { .. } => {
                self.active.send_replace(None);
                return;
            }
            _ => return,
        };
        // Start and recovery are the only transitions that acquire turn custody.
        self.cancel = Some(self.root.child_token());
        self.active.send_replace(Some(turn));
        self.settled = watch::channel(None).0;
        self.cleanup_start = self.report.cleanup_errors.len();
        self.overflow_retried = false;
        if matches!(
            entry,
            Entry::TurnStarted {
                origin: PromptOrigin::Continuation,
                ..
            }
        ) && let Some(task) = &mut self.task
        {
            task.last = turn;
        } else {
            let (request, stop) = mpsc::channel(1);
            self.task = Some(Task {
                request,
                stop: Some(stop),
                first: turn,
                last: turn,
                cleanup: self.cleanup_start,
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
        if task.joined.borrow().is_some() {
            return Ok(());
        }
        let end = self.settled.borrow();
        let result = end
            .as_ref()
            .ok_or_else(|| MachineError::InvalidEvent("idle task without settlement".into()))?;
        let errors = &self.report.cleanup_errors[task.cleanup..];
        if !errors.is_empty()
            || !matches!(result, Ok(end) if end.outcome == ion_session::TurnOutcome::Completed)
        {
            self.follow_ups.discard();
        }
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
                && (turn == task.first || turn == task.last)
            {
                return Ok(task.joined.subscribe());
            }
            if !logical
                && let Some(Ok(sum)) = self.settled.borrow().as_ref()
                && sum.turn == turn
            {
                return Ok(self.settled.subscribe());
            }
            // Older journals committed a summary between TurnEnded and the
            // continuation. Never scan past an unrelated admission.
            let (summary, next) = self
                .store
                .call(move |s| {
                    let summary = s.summary(turn)?;
                    let next = if logical
                        && let Some(end) = &summary
                        && end.outcome == ion_session::TurnOutcome::Completed
                        && let Some(rec) = s
                            .journal()
                            .records_from(end.rev, 2)?
                            .into_iter()
                            .find(|r| !matches!(r.entry, Entry::Compaction { .. }))
                        && let Entry::TurnStarted {
                            turn: next,
                            origin: PromptOrigin::Continuation,
                            ..
                        } = rec.entry
                        && turn.0.checked_add(1) == Some(next.0)
                    {
                        Some(next)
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
