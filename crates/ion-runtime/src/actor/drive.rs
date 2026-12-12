use ion_core::{AttemptId, CommitPlan, Effect, Entry, LiveTail, MachineError, TurnId};
use ion_wire::{ContentPart, Response, StopReason, WireError};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    SessionActor,
    batch::Room,
    compact::Mode,
    work::{self, Call, Model, ToolDone},
};
use crate::RuntimeError;

pub(super) enum Work {
    Idle,
    Model(JoinHandle<Done>),
    Compact(JoinHandle<Done>),
    Restore {
        cancel: CancellationToken,
        join: JoinHandle<Done>,
    },
    Tools {
        results: mpsc::Receiver<(Call, ToolDone)>,
        join: JoinHandle<Done>,
    },
}

pub(super) struct Approved(Room);

impl Approved {
    pub fn room(self) -> Room {
        self.0
    }
}

pub(super) enum Done {
    Authorized(Box<super::compact::Dispatch>),
    Model(TurnId, AttemptId, bool, Room, Result<Response, WireError>),
    Prepared(TurnId, AttemptId, Room, Result<Model, WireError>),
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

    pub async fn next(&mut self, hook_running: bool) -> Result<Done, RuntimeError> {
        let join = match self {
            Self::Idle => return std::future::pending().await,
            Self::Model(join) | Self::Compact(join) | Self::Restore { join, .. } => join,
            Self::Tools { results, join } => {
                // The worker drops its sender before it joins. Drain in order even
                // when the join is already ready, without racing two select arms.
                if let Some(result) = results.recv().await {
                    return Ok(Done::Tool(Box::new(Ok(result))));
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
            Self::Idle => return,
            Self::Model(join) | Self::Compact(join) => join,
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
                if attempt.0 > self.profile.max_steps {
                    self.work = Work::Model(tokio::spawn(async move {
                        Done::Model(
                            turn,
                            attempt,
                            false,
                            Room::new(0),
                            Err(WireError::InvalidRequest("turn step limit reached".into())),
                        )
                    }));
                    return Ok(());
                }
                self.activate_for_request(turn, attempt).await?;

                self.request_model(turn, attempt, true).await?;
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

    pub(super) async fn complete(&mut self, out: Done) -> Result<(), RuntimeError> {
        match out {
            Done::Authorized(job) => self.dispatch_model(*job).await?,
            Done::Model(turn, attempt, sent_images, room, out) => {
                let cancel = self.token()?;
                if matches!(out, Err(WireError::UnsupportedImage(_)))
                    && sent_images
                    && self.images_unsupported.as_ref() != Some(&self.profile.model)
                    && !cancel.is_cancelled()
                {
                    self.images_unsupported = Some(self.profile.model.clone());
                    self.store.port().live(turn, LiveTail::default()).await?;
                    return self.request_model(turn, attempt, false).await;
                }
                let out = out.and_then(|resp| work::check_window(&self.profile, resp));
                if let Err(err @ WireError::ContextOverflow(_)) = &out
                    && self.profile.compaction.enabled
                    && !self.overflow_retried
                    && !cancel.is_cancelled()
                {
                    self.overflow_retried = true;
                    self.store.port().live(turn, LiveTail::default()).await?;
                    if self
                        .start_compaction(Mode::Overflow(turn, attempt, err.clone()), None)
                        .await?
                        || self.retry_pruned(turn, attempt).await?
                    {
                        return Ok(());
                    }
                }
                match out {
                    Ok(resp)
                        if !cancel.is_cancelled()
                            && matches!(resp.stop, StopReason::EndTurn | StopReason::ToolUse)
                            && resp
                                .parts
                                .iter()
                                .any(|part| matches!(part, ContentPart::ToolCall { .. })) =>
                    {
                        let p = self.profile.clone();
                        self.work = Work::Model(tokio::spawn(async move {
                            Done::Prepared(
                                turn,
                                attempt,
                                room,
                                work::prepare(resp, &p, turn, &cancel).await,
                            )
                        }));
                    }
                    out => {
                        self.finish_model(
                            turn,
                            attempt,
                            out.map(|response| Model {
                                response,
                                rejected: Vec::new(),
                            }),
                        )
                        .await?
                    }
                }
            }
            Done::Prepared(turn, attempt, room, out) => {
                let approved = out.is_ok().then_some(Approved(room));
                let ev = work::model_event(&self.profile, turn, attempt, out);
                self.advance(ev, approved).await?;
            }
            Done::Compacted(out) => self.finish_compaction(*out).await?,
            Done::Restored(job, out) => self.finish_recovery(job, out).await?,
            Done::Tool(result) => {
                if self.work.idle() {
                    self.store
                        .call(|s| {
                            s.set_live(LiveTail::default());
                            Ok(())
                        })
                        .await?;
                }
                let (call, done) = (*result)?;
                self.complete_tool(call, done).await?;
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
            .observe(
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

    pub(super) async fn finish_model(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
        out: Result<Model, WireError>,
    ) -> Result<(), RuntimeError> {
        self.advance(work::model_event(&self.profile, turn, attempt, out), None)
            .await
    }

    pub(super) fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}
