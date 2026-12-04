use ion_core::{
    AttemptId, DispatchedCall, Effect, Event, LiveTail, MachineError, ToolStatus, TurnId,
    batch_allowance,
};
use ion_wire::{ContentPart, Request, Response, StopReason, WireError};
use std::time::Duration;

use tokio::{task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{Notice, PostToolCall, RuntimeError, ToolContext, ToolOutput};

use super::{
    SessionActor,
    work::{self, CAP, Call, Model, ToolDone},
};

pub(super) struct Work {
    pub join: JoinHandle<Done>,
}

pub(super) enum Done {
    Model(TurnId, AttemptId, Result<Response, WireError>),
    Prepared(TurnId, AttemptId, Result<Model, WireError>),
    Tool(Call, ToolDone),
}

impl SessionActor {
    pub(super) async fn effect(&mut self, eff: Effect) -> Result<(), RuntimeError> {
        match eff {
            Effect::CallModel { turn, attempt } => {
                let p = self.profile.clone();
                let cfg = p.clone();
                let out = self.store.call(move |s| Ok(s.project(&cfg))).await?;
                self.budget = p
                    .context
                    .max_input_bytes
                    .saturating_sub(p.context.reply_reserve_bytes)
                    .saturating_sub(out.estimated_bytes);
                let req = Request {
                    model: p.model.clone(),
                    system: p.system.clone(),
                    messages: out.messages,
                    tools: p.tools.specs().cloned().collect(),
                    max_output: p.max_output,
                    effort: p.effort,
                    continuation: None,
                };
                let notices = self.notices.clone();
                let cancel = self
                    .cancel
                    .get_or_insert_with(CancellationToken::new)
                    .clone();
                self.work = Some(Work {
                    join: tokio::spawn(async move {
                        Done::Model(turn, attempt, work::model(&p, req, &notices, &cancel).await)
                    }),
                });
            }
            Effect::RunTools { calls, .. } => {
                self.cancel.get_or_insert_with(CancellationToken::new);
                self.calls = calls.into();
                if !self.approved {
                    let cfg = &self.profile.context;
                    let p = self.profile.clone();
                    let out = self.store.call(move |s| Ok(s.project(&p))).await?;
                    self.budget = cfg
                        .max_input_bytes
                        .saturating_sub(cfg.reply_reserve_bytes)
                        .saturating_sub(out.estimated_bytes);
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
            Done::Tool(call, done) => self.observe(call, done).await?,
        }
        Ok(())
    }

    async fn finish_model(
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
        self.publish(Notice::Live(LiveTail::default()));
        self.advance(ev).await
    }

    pub(super) async fn dispatch(&mut self) -> Result<(), RuntimeError> {
        let slots = self.calls.len();
        let Some(DispatchedCall {
            generation,
            occ,
            call_id,
            tool,
            args,
            ..
        }) = self.calls.pop_front()
        else {
            return Ok(());
        };
        let call = Call {
            generation,
            occ,
            call_id,
            tool,
        };
        let head = self.head().await?;
        let a = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let turn = a.turn;
        if a.stopping {
            self.observe(
                call,
                ToolDone {
                    status: ToolStatus::Skipped,
                    out: ToolOutput {
                        model_view: "Tool skipped because the turn was stopped.".into(),
                        ..ToolOutput::default()
                    },
                    cleanup: None,
                },
            )
            .await?;
            return Ok(());
        }
        let cancel = self.token()?;
        let ctx = ToolContext {
            cwd: self.profile.cwd.clone(),
            cancel: cancel.child_token(),
            byte_budget: batch_allowance(self.budget, slots, CAP),
        };
        let scope = self.store.effect_scope();
        let p = self.profile.clone();
        let approved = self.approved;
        self.work = Some(Work {
            join: tokio::spawn(async move {
                let mut done = super::EFFECT
                    .scope(
                        scope,
                        work::tool(p.clone(), &call, args, turn, ctx, approved),
                    )
                    .await;
                let post = PostToolCall {
                    turn,
                    occ: call.occ,
                    tool: call.tool.clone(),
                    status: done.status,
                    bytes: done.out.bytes(),
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {}
                    out = p.hooks.post_tool(&post) => {
                        if let Err(err) = out {
                            let msg = done.cleanup.get_or_insert_with(String::new);
                            if !msg.is_empty() {
                                msg.push_str(", ");
                            }
                            msg.push_str(&err.to_string());
                        }
                    }
                }
                Done::Tool(call, done)
            }),
        });
        Ok(())
    }

    async fn observe(&mut self, call: Call, done: ToolDone) -> Result<(), RuntimeError> {
        if let Some(err) = done.cleanup {
            self.report.cleanup_errors.push(err);
        }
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
        let n = images.iter().fold(model_view.len(), |n, img| {
            n.saturating_add(img.media_type.len())
                .saturating_add(img.data_b64.len())
        });
        self.budget = self.budget.saturating_sub(n);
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

    fn token(&self) -> Result<CancellationToken, RuntimeError> {
        self.cancel
            .clone()
            .ok_or_else(|| MachineError::NoActiveTurn.into())
    }
}
