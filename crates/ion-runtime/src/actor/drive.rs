use ion_core::{AttemptId, CommitPlan, Effect, Entry, Event, LiveTail, MachineError, TurnId};
use ion_wire::{ContentPart, Response, StopReason, WireError};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    SessionActor,
    batch::{Batch, Room, describe},
    compact::Mode,
    work::{self, CAP, Call, Model, ToolDone},
};
use crate::RuntimeError;

pub(super) struct Work {
    pub join: JoinHandle<Done>,
}

pub(super) enum Done {
    Model(TurnId, AttemptId, Result<Response, WireError>),
    Prepared(TurnId, AttemptId, Result<Model, WireError>),
    Compacted(Box<super::compact::Compacted>),
    Tools(Box<Result<(Call, ToolDone), MachineError>>),
}

impl SessionActor {
    pub(super) async fn activate_for_request(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
    ) -> Result<(), RuntimeError> {
        if self.activate() {
            let authority = self.profile.authority();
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
        }
        Ok(())
    }

    pub(super) async fn effect(&mut self, eff: Effect) -> Result<(), RuntimeError> {
        match eff {
            Effect::Compact {
                instructions,
                continuation,
            } => {
                self.requested_compaction(instructions, continuation)
                    .await?;
            }
            Effect::CallModel { turn, attempt } => {
                self.cancel.get_or_insert_with(|| self.root.child_token());
                if attempt.0 > self.profile.max_steps {
                    self.work = Some(Work {
                        join: tokio::spawn(async move {
                            Done::Model(
                                turn,
                                attempt,
                                Err(WireError::InvalidRequest("turn step limit reached".into())),
                            )
                        }),
                    });
                    return Ok(());
                }
                self.activate_for_request(turn, attempt).await?;

                self.request_model(turn, attempt, true).await?;
            }
            Effect::RunTools {
                calls, operator, ..
            } => {
                self.cancel.get_or_insert_with(|| self.root.child_token());
                self.calls = calls.into();
                if operator {
                    self.room = Room::new(CAP);
                } else if !self.approved {
                    self.room =
                        Room::estimate(&self.store.port(), self.profile.clone(), &self.id).await?;
                }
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
        let out = match out {
            Done::Model(turn, attempt, out) => {
                let sent_images = std::mem::take(&mut self.sent_images);
                if matches!(out, Err(WireError::UnsupportedImage(_)))
                    && sent_images
                    && self.images_unsupported.as_ref() != Some(&self.profile.model)
                    && self.cancel.as_ref().is_some_and(|c| !c.is_cancelled())
                {
                    self.images_unsupported = Some(self.profile.model.clone());
                    self.store.port().live(turn, LiveTail::default()).await?;
                    return self.request_model(turn, attempt, false).await;
                }
                let out = out.and_then(|resp| work::check_window(&self.profile, resp));
                if let Err(err @ WireError::ContextOverflow(_)) = &out
                    && self.profile.compaction.enabled
                    && !self.overflow_retried
                    && self.cancel.as_ref().is_some_and(|c| !c.is_cancelled())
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
                Done::Model(turn, attempt, out)
            }
            out => out,
        };
        match out {
            Done::Model(turn, attempt, Ok(resp))
                if self.cancel.as_ref().is_some_and(|c| !c.is_cancelled())
                    && matches!(resp.stop, StopReason::EndTurn | StopReason::ToolUse)
                    && resp
                        .parts
                        .iter()
                        .any(|part| matches!(part, ContentPart::ToolCall { .. })) =>
            {
                let p = self.profile.clone();
                let cancel = self.token()?;
                self.work = Some(Work {
                    join: tokio::spawn(async move {
                        Done::Prepared(turn, attempt, work::prepare(resp, &p, turn, &cancel).await)
                    }),
                });
            }
            Done::Model(turn, attempt, out) => {
                self.finish_model(
                    turn,
                    attempt,
                    out.map(|response| Model {
                        response,
                        rejected: Vec::new(),
                    }),
                )
                .await?;
            }
            Done::Prepared(turn, attempt, out) => {
                self.approved = out.is_ok();
                self.finish_model(turn, attempt, out).await?;
                if self.calls.is_empty() {
                    self.approved = false;
                }
            }
            Done::Compacted(out) => self.finish_compaction(*out).await?,
            Done::Tools(last) => {
                // A send can become ready between polling the receiver and the join.
                if let Some(mut results) = self.tool_results.take() {
                    while let Ok((call, done)) = results.try_recv() {
                        self.complete_tool(call, done).await?;
                    }
                }
                let err = self.terminal.borrow().clone();
                if let Some(err) = err {
                    return Err(err);
                }
                self.store
                    .call(|s| {
                        s.set_live(LiveTail::default());
                        Ok(())
                    })
                    .await?;
                let (call, done) = (*last)?;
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
        let err = self.terminal.borrow().clone();
        if let Some(err) = err {
            return Err(err);
        }
        // A panicked tool is an ordinary Unknown observation: its effects
        // were joined in run_scoped, so committing it preserves sibling
        // outcomes instead of failing the actor mid-batch.
        let ev = self
            .room
            .observe(
                &self.store.port(),
                &self.profile,
                call,
                done,
                &mut self.report.cleanup_errors,
            )
            .await?;
        self.advance(ev).await?;
        if self.calls.is_empty() {
            self.approved = false;
        }
        Ok(())
    }

    pub(super) async fn finish_model(
        &mut self,
        turn: TurnId,
        attempt: AttemptId,
        out: Result<Model, WireError>,
    ) -> Result<(), RuntimeError> {
        let wall_ms = self.profile.clock.now_wall();
        let ev = match out {
            Ok(model) => Event::ModelDone {
                turn,
                attempt,
                resp: model.response,
                rejected: model.rejected,
                wall_ms,
            },
            Err(err) => Event::ModelFailed {
                turn,
                attempt,
                err,
                wall_ms,
            },
        };
        self.advance(ev).await
    }

    pub(super) async fn dispatch(&mut self) -> Result<(), RuntimeError> {
        let head = self.head().await?;
        let a = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        if a.stopping {
            if let Some(first) = self.calls.pop_front() {
                self.complete_tool(describe(first, a.is_operator()).0, ToolDone::skipped())
                    .await?;
            }
            return Ok(());
        }
        let batch = Batch {
            port: self.store.port(),
            id: self.id.clone(),
            path: self.path.clone(),
            profile: self.profile.clone(),
            catalog: self.catalog.clone(),
            children: self.children.clone(),
            depth: self.depth,
            terminal: self.terminal.clone(),
        };
        let cancel = self.token()?;
        let mut group = batch
            .group(&mut self.calls, a, &self.room, cancel, self.approved)
            .await?;
        let (results, recv) = mpsc::channel(1);
        self.tool_results = Some(recv);
        self.work = Some(Work {
            join: tokio::spawn(async move {
                loop {
                    match group.next().await {
                        Ok(result) if !group.finished() => {
                            let _ = results.send(result).await;
                        }
                        last => return Done::Tools(Box::new(last)),
                    }
                }
            }),
        });
        Ok(())
    }

    pub(super) fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}
