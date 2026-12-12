use ion_core::{
    AttemptId, CommitPlan, DispatchedCall, Effect, Event, LiveTail, MachineError, SessionId,
    TurnId, plan_compaction, prepare_compaction_prefix, project_with_envelope,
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
        compact,
        scope::MAX_ACTIVE_CHILDREN,
        work,
    },
};

impl Driver {
    pub(super) async fn drive(
        &self,
        id: SessionId,
        mut turn: TurnId,
        mut effects: Vec<Effect>,
    ) -> Result<TurnSummary, RuntimeError> {
        let mut cleanup = Vec::new();
        let mut approved = false;
        while let Some(effect) = effects.pop() {
            match effect {
                Effect::CallModel { turn, attempt } => {
                    let result = self.model(&id, turn, attempt).await?;
                    let wall_ms = self.profile.clock.now_wall();
                    approved = result.is_ok();
                    let ev = match result {
                        Ok(m) => Event::ModelDone {
                            turn,
                            attempt,
                            resp: m.response,
                            rejected: m.rejected,
                            wall_ms,
                        },
                        Err(err) => Event::ModelFailed {
                            turn,
                            attempt,
                            err,
                            wall_ms,
                        },
                    };
                    effects.extend(self.advance(ev).await?);
                }
                Effect::RunTools { turn, calls, .. } => {
                    effects.extend(self.tools(&id, turn, calls, approved, &mut cleanup).await?);
                    approved = false;
                }
                Effect::Compact {
                    instructions,
                    continuation,
                } => {
                    self.compact(&id, instructions).await?;
                    if let Some(next) = continuation {
                        turn = next;
                        effects.push(Effect::CallModel {
                            turn,
                            attempt: AttemptId(1),
                        });
                    }
                }
                Effect::CancelActive { .. } => {
                    return Err(MachineError::InvalidEvent("stop outside effect".into()).into());
                }
            }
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
        id: &SessionId,
        turn: TurnId,
        attempt: AttemptId,
    ) -> Result<Result<work::Model, WireError>, RuntimeError> {
        let p = self.profile.clone();
        let envelope = p.envelope(id);
        let ctx = self
            .port
            .call(move |s| {
                let a = s
                    .journal()
                    .head()?
                    .active
                    .ok_or(MachineError::NoActiveTurn)?;
                let records = compact::attempt_context(s.context(), a.last_attempt_input_rev);
                Ok(project_with_envelope(
                    &records,
                    &p.replay_source(),
                    &p.context,
                    envelope,
                ))
            })
            .await?;
        let cancel = CancellationToken::new();
        let p = &self.profile;
        self.joined(&cancel, async {
            if attempt.0 > p.max_steps {
                return Err(WireError::InvalidRequest("turn step limit reached".into()));
            }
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
        id: &SessionId,
        instructions: Option<String>,
    ) -> Result<(), RuntimeError> {
        let p = self.profile.clone();
        let envelope = p.envelope(id);
        let plan = self
            .port
            .call(move |s| {
                let mut cfg = p.context.clone();
                cfg.keep_recent_turns = 0;
                let records = s.context();
                Ok(
                    prepare_compaction_prefix(records, &cfg, instructions.as_deref()).map(|plan| {
                        (
                            plan,
                            plan_compaction(records, &p.replay_source(), &cfg, envelope),
                        )
                    }),
                )
            })
            .await?;
        let Some((plan, fallback)) = plan else {
            return Ok(());
        };
        let _ = self.notices.send(Notice::Compacting(true));
        let p = self.profile.clone();
        let summary = compact::summarize(&p, plan, id.0.clone(), &self.stop)
            .await
            .ok();
        if self.stop.is_cancelled() {
            let _ = self.notices.send(Notice::Compacting(false));
            return Ok(());
        }
        let result =
            self.port
                .call(move |s| {
                    let rev = s.journal().head()?.rev;
                    let limit = p
                        .context
                        .max_input_bytes
                        .saturating_sub(p.context.reply_reserve_bytes);
                    if let Some(entry) = summary.into_iter().chain(fallback).find(|entry| {
                        compact::fits(s.context(), &p, envelope, rev, entry, limit, None)
                    }) {
                        s.commit(CommitPlan {
                            expected_rev: rev,
                            entries: vec![entry],
                        })?;
                    }
                    Ok(())
                })
                .await;
        let _ = self.notices.send(Notice::Compacting(false));
        result
    }
}
