use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use ion_core::{
    ActiveTool, AttemptId, CommitPlan, DispatchedCall, Effect, Event, LiveTail, MachineError,
    PromptOrigin, SessionId, ToolStatus, TurnId, batch_allowance, plan_compaction,
    prepare_compaction_prefix, project_with_envelope,
};
use ion_wire::WireError;
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::Driver;
use crate::{
    CatalogHandle, Notice, RuntimeError, ToolContext, ToolError, TurnSummary,
    actor::{
        EffectTracker, Progress, Scope, compact, drive::describe, progress,
        scope::MAX_ACTIVE_CHILDREN, work,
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
                    let p = self.profile.clone();
                    let envelope = p.envelope(&id);
                    let bytes = self
                        .port
                        .call(move |s| Ok(s.estimate_request_bytes(&p, envelope)))
                        .await?;
                    let cfg = &self.profile.context;
                    let mut remaining = cfg
                        .max_input_bytes
                        .saturating_sub(cfg.reply_reserve_bytes)
                        .saturating_sub(bytes);
                    let mut images = crate::TOOL_IMAGE_BYTES;
                    let mut calls = calls.into_iter();
                    while let Some(call) = calls.next() {
                        let budget = batch_allowance(remaining, calls.len() + 1, work::CAP);
                        let (call, mut done) = self.tool(&id, turn, call, budget, approved).await?;
                        if let Some(err) = done.cleanup.take() {
                            cleanup.push(err);
                        }
                        let n = done.admit_images(images);
                        images -= n;
                        work::bound(&mut done.out, budget.saturating_sub(n));
                        remaining = remaining.saturating_sub(work::view_bytes(&done.out));
                        let out = done.out;
                        let complete = done.status != ToolStatus::Unknown && !out.raw_truncated;
                        let artifact = self
                            .port
                            .call(move |s| s.seal(out.raw, out.capture, complete))
                            .await?;
                        effects.extend(
                            self.advance(Event::ToolObserved {
                                generation: call.generation,
                                occ: call.occ,
                                call_id: call.call_id,
                                tool: call.tool,
                                status: done.status,
                                model_view: out.model_view,
                                artifact,
                                images: out.images,
                                compact: done.compact,
                                wall_ms: self.profile.clock.now_wall(),
                            })
                            .await?,
                        );
                    }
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
            () = self.stop.cancelled() => {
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

    async fn tool(
        &self,
        id: &SessionId,
        turn: TurnId,
        call: DispatchedCall,
        budget: usize,
        approved: bool,
    ) -> Result<(work::Call, work::ToolDone), RuntimeError> {
        let (call, args) = describe(call, false);
        if self.stop.is_cancelled() {
            self.advance(Event::StopRequested {
                wall_ms: self.profile.clock.now_wall(),
            })
            .await?;
            return Ok((call, work::ToolDone::skipped()));
        }
        let p = &self.profile;
        let cancel = CancellationToken::new();
        let mut ctx = ToolContext::new(p.cwd.clone(), cancel.clone(), budget);
        ctx.policy = p.policy.clone();
        if call.tool == "compact"
            && self
                .port
                .call(|s| {
                    let a = s
                        .journal()
                        .head()?
                        .active
                        .ok_or(MachineError::NoActiveTurn)?;
                    Ok(a.prompt == Some(PromptOrigin::User) && !a.compaction_scheduled())
                })
                .await?
        {
            ctx.compact = Some(Arc::default());
        }
        let terminal = watch::channel(None).0;
        ctx.scope = Some(Scope {
            tracker: EffectTracker::new(self.port.clone(), cancel.clone()),
            port: self.port.clone(),
            profile: p.clone(),
            catalog: CatalogHandle::restricted(p.tools.clone()),
            path: self.path.clone(),
            session: id.clone(),
            children: Arc::new(Semaphore::new(MAX_ACTIVE_CHILDREN)),
            session_depth: 0,
            tool_depth: 0,
            turn,
            generation: call.generation,
            occ: call.occ,
            cancel: cancel.clone(),
            calls: Arc::default(),
            budget: Arc::new(Mutex::new(budget)),
            terminal: terminal.clone(),
        });
        let live = LiveTail {
            active_tools: vec![ActiveTool::new(call.tool.clone())],
            ..Default::default()
        };
        self.port.live(turn, live.clone()).await?;
        let (tx, rx) = watch::channel(live);
        ctx.progress = Progress::new(&tx, 0);
        let job = work::run_scoped(p.clone(), &call, args, turn, ctx, approved);
        let done = self
            .joined(&cancel, progress::run(job, rx, self.port.clone(), turn))
            .await?;
        if let Some(err) = terminal.borrow().clone() {
            return Err(err);
        }
        self.port.live(turn, LiveTail::default()).await?;
        Ok((call, done))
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
