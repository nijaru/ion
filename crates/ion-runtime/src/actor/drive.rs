use futures_util::{StreamExt, stream::FuturesUnordered};
use ion_core::{
    ActiveTool, AttemptId, CommitPlan, DispatchedCall, Effect, Entry, Event, LiveTail,
    MachineError, ToolStatus, TurnId, batch_allowance,
};
use ion_wire::{ContentPart, Response, StopReason, WireError};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{EffectTracker, RuntimeError, ToolContext, ToolOutput};

use super::{
    Progress, SessionActor,
    compact::Mode,
    progress,
    work::{self, CAP, Call, Model, ToolDone},
};

pub(super) struct Work {
    pub join: JoinHandle<Done>,
}

pub(super) enum Done {
    Model(TurnId, AttemptId, Result<Response, WireError>),
    Prepared(TurnId, AttemptId, Result<Model, WireError>),
    Compacted(Box<super::compact::Compacted>),
    Tools(Vec<(Call, ToolDone)>),
}

impl SessionActor {
    pub(super) async fn effect(&mut self, eff: Effect) -> Result<(), RuntimeError> {
        match eff {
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
                if self.pending_compaction.as_ref().is_some_and(|s| s.finish) {
                    self.work = Some(Work {
                        join: tokio::spawn(async move {
                            Done::Model(
                                turn,
                                attempt,
                                Ok(Response {
                                    parts: vec![ContentPart::Text("Compacting context...".into())],
                                    stop: StopReason::EndTurn,
                                    usage: None,
                                    response_id: None,
                                }),
                            )
                        }),
                    });
                    return Ok(());
                }
                self.request_model(turn, attempt, true).await?;
            }
            Effect::RunTools {
                calls, operator, ..
            } => {
                self.cancel.get_or_insert_with(|| self.root.child_token());
                self.calls = calls.into();
                if operator {
                    self.budget = CAP;
                } else if !self.approved {
                    let cfg = &self.profile.context;
                    let p = self.profile.clone();
                    let envelope = p.envelope(&self.id);
                    let bytes = self
                        .store
                        .call(move |s| Ok(s.estimate_request_bytes(&p, envelope)))
                        .await?;
                    self.budget = cfg
                        .max_input_bytes
                        .saturating_sub(cfg.reply_reserve_bytes)
                        .saturating_sub(bytes);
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
                let out = match out {
                    Ok(resp)
                        if self
                            .profile
                            .compaction
                            .context_window
                            .is_some_and(|n| ion_wire::is_silent_overflow(&resp, n)) =>
                    {
                        Err(WireError::ContextOverflow(
                            "provider usage exceeded the context window".into(),
                        ))
                    }
                    out => out,
                };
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
            Done::Tools(tools) => {
                self.tool_results = None;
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
                for (call, done) in tools {
                    self.complete_tool(call, done).await?;
                }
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
        if done.panic {
            return Err(std::io::Error::other("tool panicked").into());
        }
        self.image_room = self.image_room.saturating_sub(work::image_bytes(&done.out));
        self.observe(call, done).await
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
        let slots = self.calls.len();
        let Some(first) = self.calls.pop_front() else {
            return Ok(());
        };
        let head = self.head().await?;
        let a = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let turn = a.turn;
        if a.stopping {
            self.observe(
                describe(first, a.is_operator()).0,
                ToolDone {
                    status: ToolStatus::Skipped,
                    out: ToolOutput {
                        model_view: "Tool skipped because the turn was stopped.".into(),
                        ..ToolOutput::default()
                    },
                    cleanup: None,
                    panic: false,
                    compact: None,
                },
            )
            .await?;
            return Ok(());
        }
        let cancel = self.token()?;
        let budget = batch_allowance(self.budget, slots, CAP);
        let parallel = |call: &DispatchedCall| {
            self.profile
                .tools
                .get(&call.tool)
                .is_some_and(crate::Tool::parallel)
        };
        let group = parallel(&first);
        let mut calls = vec![first];
        if group {
            let n = self.calls.iter().take_while(|call| parallel(call)).count();
            calls.extend(self.calls.drain(..n));
        }
        // Reserve each concurrent call's share before dispatch. Completion
        // order must not determine which tool's output fits in the context.
        let (room, image_room) = if calls.len() > 1 {
            (self.budget / slots, self.image_room / slots)
        } else {
            (self.budget, self.image_room)
        };
        let image_room = image_room.min(room);
        let active_tools = calls
            .iter()
            .map(|call| {
                let label = ion_core::transcript::tool_target(&call.tool, &call.args).map_or_else(
                    || call.tool.clone(),
                    |target| format!("{}: {target}", call.tool),
                );
                ActiveTool::new(label)
            })
            .collect();
        let live = LiveTail {
            active_tools,
            ..LiveTail::default()
        };
        let port = self.store.port();
        port.live(turn, live.clone()).await?;
        let (tx, rx) = tokio::sync::watch::channel(live);
        let mut jobs: FuturesUnordered<_> = calls
            .into_iter()
            .enumerate()
            .map(|(i, call)| {
                let (call, args) = describe(call, a.is_operator());
                let mut ctx = self.tool_context(&call, a, cancel.child_token(), budget);
                ctx.progress = Progress::new(&tx, i);
                let p = self.profile.clone();
                let approved = self.approved;
                async move {
                    let mut done = work::run_scoped(p, &call, args, turn, ctx, approved).await;
                    let n = done.admit_images(image_room);
                    work::bound(&mut done.out, room.saturating_sub(n));
                    (call, done)
                }
            })
            .collect();
        let (results, recv) = mpsc::channel(1);
        self.tool_results = Some(recv);
        self.work = Some(Work {
            join: tokio::spawn(async move {
                let run = async move {
                    // Each observation is independent. The final result
                    // follows the worker join, before the next model dispatch.
                    while let Some(result) = jobs.next().await {
                        if jobs.is_empty() {
                            return vec![result];
                        }
                        // A failed actor drops the receiver, but we still join
                        // every effect before releasing custody.
                        let _ = results.send(result).await;
                    }
                    Vec::new()
                };
                Done::Tools(progress::run(run, rx, port, turn).await)
            }),
        });
        Ok(())
    }

    fn tool_context(
        &self,
        call: &Call,
        active: &ion_core::ActiveTurnSummary,
        cancel: CancellationToken,
        budget: usize,
    ) -> ToolContext {
        let mut ctx = ToolContext::new(self.profile.cwd.clone(), cancel, budget);
        ctx.policy = self.profile.policy.clone();
        if active.prompt == Some(ion_core::PromptOrigin::User)
            && self.profile.compaction.enabled
            && self.summarizer_available()
            && self.pending_compaction.is_none()
            && call.tool == "compact"
        {
            ctx.compact = Some(Arc::default());
        }
        let port = self.store.port();
        ctx.scope = Some(super::Scope {
            tracker: EffectTracker::new(port.clone(), ctx.cancel.clone()),
            port,
            profile: self.profile.clone(),
            catalog: self.catalog.with_active(self.profile.tools.clone()),
            path: self.path.clone(),
            session: self.id.clone(),
            children: self.children.clone(),
            session_depth: self.depth,
            tool_depth: 0,
            turn: active.turn,
            generation: call.generation,
            occ: call.occ,
            cancel: ctx.cancel.clone(),
            calls: Arc::default(),
            budget: Arc::new(Mutex::new(budget)),
            terminal: self.terminal.clone(),
        });
        ctx
    }

    async fn observe(&mut self, call: Call, done: ToolDone) -> Result<(), RuntimeError> {
        if let Some(err) = done.cleanup {
            self.report.cleanup_errors.push(err);
        }
        self.budget = self.budget.saturating_sub(work::view_bytes(&done.out));
        let ToolOutput {
            model_view,
            raw,
            capture,
            raw_truncated,
            images,
            ..
        } = done.out;
        let complete = done.status != ToolStatus::Unknown && !raw_truncated;
        let artifact = if raw.is_some() || capture.is_some() {
            self.store
                .call(move |s| s.seal(raw, capture, complete))
                .await?
        } else {
            None
        };
        if let Some(request) = done.compact {
            let mut scheduled = super::compact::Scheduled {
                request,
                finish: true,
            };
            if self
                .head()
                .await?
                .active
                .ok_or(MachineError::NoActiveTurn)?
                .steer_pending
            {
                scheduled.defer();
            }
            self.pending_compaction = Some(scheduled);
        }
        self.advance(Event::ToolObserved {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            status: done.status,
            model_view,
            artifact,
            images,
            wall_ms: self.profile.clock.now_wall(),
        })
        .await?;
        if self.calls.is_empty() {
            self.approved = false;
        }
        Ok(())
    }

    pub(super) fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}

fn describe(call: DispatchedCall, operator: bool) -> (Call, serde_json::Value) {
    (
        Call {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            operator,
        },
        call.args,
    )
}
