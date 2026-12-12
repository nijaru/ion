use ion_core::{
    AttemptId, DispatchedCall, Effect, Event, LiveTail, MachineError, ProjectedContext, SessionId,
    TurnId,
};
use ion_wire::WireError;
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::Driver;
use crate::{
    CatalogHandle, Notice, RuntimeError, ToolError, TurnSummary,
    actor::{
        batch::{Batch, Room},
        compact::{self, Context, Mode},
        scope::MAX_ACTIVE_CHILDREN,
        work,
    },
};

impl Driver {
    pub(super) async fn drive(
        &self,
        id: SessionId,
        mut turn: TurnId,
        effects: Vec<Effect>,
    ) -> Result<TurnSummary, RuntimeError> {
        let mut cleanup = Vec::new();
        let mut approved = false;
        let mut retried = false;
        let ctx = Context {
            port: self.port.clone(),
            profile: &self.profile,
            id: &id,
        };
        let mut effects = VecDeque::from(effects);
        while let Some(effect) = effects.pop_front() {
            let (attempt, instructions) = match effect {
                Effect::CallModel {
                    turn: current,
                    attempt,
                } => {
                    turn = current;
                    (attempt, None)
                }
                Effect::Compact {
                    instructions,
                    continuation: Some(next),
                } => {
                    retried = false;
                    turn = next;
                    self.active.send_replace(Some(next));
                    (
                        AttemptId(1),
                        Some(compact::continuation_instructions(instructions)),
                    )
                }
                Effect::Compact {
                    instructions,
                    continuation: None,
                } => {
                    self.active.send_replace(None);
                    self.compact(&ctx, Mode::Manual, instructions).await?;
                    continue;
                }
                Effect::RunTools { turn, calls, .. } => {
                    effects.extend(self.tools(&id, turn, calls, approved, &mut cleanup).await?);
                    approved = false;
                    continue;
                }
                Effect::CancelActive { .. } => {
                    return Err(MachineError::InvalidEvent("stop outside effect".into()).into());
                }
            };
            let result = self
                .model(&ctx, turn, attempt, instructions, &mut retried)
                .await?;
            approved = result.is_ok();
            let ev = work::model_event(&self.profile, turn, attempt, result);
            effects.extend(self.advance(ev).await?);
        }
        let end = self
            .port
            .call(move |s| {
                s.summary(turn)?.ok_or_else(|| {
                    MachineError::InvalidEvent("task exited without settlement".into()).into()
                })
            })
            .await?;
        if end.outcome == ion_core::TurnOutcome::Stopped {
            match tokio::time::timeout(Duration::from_secs(2), self.profile.hooks.on_stop(turn))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => cleanup.push(err.to_string()),
                Err(_) => cleanup.push("stop hook timed out".into()),
            }
        }
        if !cleanup.is_empty() {
            return Err(ToolError::Cleanup(cleanup.join("; ")).into());
        }
        Ok(end)
    }

    // Never drop an effect future on stop, even if committing the stop failed.
    async fn joined<T>(
        &self,
        cancel: &CancellationToken,
        work: impl Future<Output = T>,
    ) -> Result<T, RuntimeError> {
        tokio::pin!(work);
        tokio::select! {
            biased;
            () = self.stop.cancelled(), if !cancel.is_cancelled() => {
                let stopped = self.advance(Event::StopRequested {wall_ms:self.profile.clock.now_wall()}).await;
                cancel.cancel();
                let out = work.await;
                stopped?;
                Ok(out)
            }
            out = &mut work => Ok(out),
        }
    }

    async fn model(
        &self,
        ctx: &Context<'_>,
        turn: TurnId,
        attempt: AttemptId,
        instructions: Option<String>,
        retried: &mut bool,
    ) -> Result<Result<work::Model, WireError>, RuntimeError> {
        if attempt.0 > self.profile.max_steps {
            return Ok(Err(WireError::InvalidRequest(
                "turn step limit reached".into(),
            )));
        }
        let mut projection = ctx.project().await?;
        *retried |= projection.pruned;
        if (instructions.is_some() || projection.compact)
            && !self.stop.is_cancelled()
            && self
                .compact(ctx, Mode::BeforeModel(turn, attempt), instructions)
                .await?
        {
            projection = ctx.project().await?;
        }
        let out = self.request(ctx.id, turn, projection.out).await?;
        let Err(err @ WireError::ContextOverflow(_)) = out else {
            return Ok(out);
        };
        if *retried || !self.profile.compaction.enabled || self.stop.is_cancelled() {
            return Ok(Err(err));
        }
        *retried = true;
        self.port.live(turn, LiveTail::default()).await?;
        let saved = self
            .compact(ctx, Mode::Overflow(turn, attempt, err.clone()), None)
            .await?;
        if self.stop.is_cancelled() {
            self.advance(Event::StopRequested {
                wall_ms: self.profile.clock.now_wall(),
            })
            .await?;
            return Ok(Err(err));
        }
        let next = match ctx.prune(attempt).await? {
            Some(out) => out,
            None if saved => ctx.project().await?.out,
            None => return Ok(Err(err)),
        };
        self.request(ctx.id, turn, next).await
    }

    async fn request(
        &self,
        id: &SessionId,
        turn: TurnId,
        ctx: ProjectedContext,
    ) -> Result<Result<work::Model, WireError>, RuntimeError> {
        let cancel = CancellationToken::new();
        let p = &self.profile;
        self.joined(&cancel, async {
            let req = p.request(id, ctx.messages);
            let resp = work::model(
                p,
                p.provider.as_ref(),
                req,
                Some((&self.port, turn)),
                &cancel,
            )
            .await?;
            work::prepare(work::check_window(p, resp)?, p, turn, &cancel).await
        })
        .await
    }

    async fn tools(
        &self,
        id: &SessionId,
        turn: TurnId,
        calls: Vec<DispatchedCall>,
        approved: bool,
        cleanup: &mut Vec<String>,
    ) -> Result<Vec<Effect>, RuntimeError> {
        let mut queue = VecDeque::from(calls);
        let mut room = Room::estimate(&self.port, self.profile.clone(), id).await?;
        let batch = Batch {
            port: self.port.clone(),
            id: id.clone(),
            path: self.path.clone(),
            profile: self.profile.clone(),
            catalog: CatalogHandle::restricted(self.profile.tools.clone()),
            children: Arc::new(Semaphore::new(MAX_ACTIVE_CHILDREN)),
            depth: 0,
            terminal: watch::channel(None).0,
        };
        let mut effects = Vec::new();
        while !queue.is_empty() {
            let active = self
                .port
                .call(|s| {
                    Ok(s.journal()
                        .head()?
                        .active
                        .ok_or(MachineError::NoActiveTurn)?)
                })
                .await?;
            let cancel = CancellationToken::new();
            let mut group = batch
                .group(&mut queue, &active, &room, cancel.clone(), approved)
                .await?;
            let result = async {
                while !group.finished() {
                    let (call, done) = self.joined(&cancel, group.next()).await??;
                    if let Some(err) = batch.terminal.borrow().clone() {
                        return Err(err);
                    }
                    if group.finished() {
                        self.port.live(turn, LiveTail::default()).await?;
                    }
                    let ev = room
                        .observe(&self.port, &self.profile, call, done, cleanup)
                        .await?;
                    effects.extend(self.advance(ev).await?);
                }
                Ok::<_, RuntimeError>(())
            }
            .await;
            if let Err(err) = result {
                cancel.cancel();
                group.drain().await;
                return Err(err);
            }
        }
        Ok(effects)
    }

    async fn compact(
        &self,
        ctx: &Context<'_>,
        mode: Mode,
        instructions: Option<String>,
    ) -> Result<bool, RuntimeError> {
        if self.stop.is_cancelled() || !self.profile.summarizer_available() {
            return Ok(false);
        }
        let Some((plan, fallback)) = ctx.plan(&mode, instructions).await? else {
            return Ok(false);
        };
        let _ = self.notices.send(Notice::Compacting(true));
        let result = async {
            let cancel = CancellationToken::new();
            let token = if matches!(mode, Mode::Manual) {
                &self.stop
            } else {
                &cancel
            };
            let job = compact::summarize(&self.profile, plan, ctx.id.0.clone(), token);
            let summary = if matches!(mode, Mode::Manual) {
                job.await
            } else {
                self.joined(&cancel, job).await?
            };
            if self.stop.is_cancelled() {
                return Ok(false);
            }
            let overflow = match mode {
                Mode::Overflow(_, attempt, _) => Some(attempt),
                _ => None,
            };
            Ok(ctx.save(summary.ok(), fallback, overflow).await?.is_some())
        }
        .await;
        let _ = self.notices.send(Notice::Compacting(false));
        result
    }
}
