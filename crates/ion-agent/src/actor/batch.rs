use std::sync::{Arc, Mutex};

use super::{
    EffectTracker, Progress, SessionActor,
    drive::{Approved, Next, Work},
    execution::{self, Admission, Call, ToolDone},
    progress,
    store::Port,
};
use crate::{RuntimeError, RuntimeProfile, ToolContext};
use futures_util::{StreamExt, stream::FuturesUnordered};
use ion_session::{
    ActiveTool, DispatchedCall, Event, LiveTail, MachineError, PromptOrigin, ToolStatus, TurnId,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub(super) use crate::turn::{Batch, Room};
use crate::turn::{Dispatch, Group, Observation};

impl Room {
    pub(super) async fn estimate(
        port: &Port,
        p: Arc<RuntimeProfile>,
    ) -> Result<Self, RuntimeError> {
        let desired = p.model_context();
        port.call(move |s| {
            let (_, env) = s.envelope(desired, &p)?;
            let bytes = ion_session::context::estimate_with_recent(
                s.context(),
                &env.source,
                p.context.keep_recent_turns,
                env.bytes(),
            );
            Ok(Self::remaining(&p.context, bytes))
        })
        .await
    }

    pub(super) async fn seal_observation(
        &mut self,
        port: &Port,
        p: &RuntimeProfile,
        call: Call,
        mut done: ToolDone,
        cleanup: &mut Vec<String>,
    ) -> Result<Event, RuntimeError> {
        if let Some(err) = done.cleanup.take() {
            cleanup.push(err);
        }
        let out = done.out;
        let complete = done.status != ToolStatus::Unknown && !out.raw_truncated;
        let artifact = if out.raw.is_some() || out.capture.is_some() {
            port.call(move |s| s.seal(out.raw, out.capture, complete))
                .await?
        } else {
            None
        };
        Ok(self.observe(
            call,
            Observation {
                compact: done.compact,
                status: done.status,
                model_view: out.model_view,
                artifact,
                images: out.images,
            },
            p.clock.now_wall(),
        ))
    }
}

impl SessionActor {
    pub(super) async fn start_batch(
        &mut self,
        calls: Vec<DispatchedCall>,
        operator: bool,
        approved: Option<Approved>,
    ) -> Result<(), RuntimeError> {
        // Only the exact step that passed preflight can spend that approval.
        // Restored calls and operator commands must recheck before dispatch.
        let (admission, room) = match approved {
            Some(approval) => (Admission::Approved, approval.room()),
            None if operator => (Admission::Operator, Room::new(crate::turn::VIEW_LIMIT)),
            None => (
                Admission::Recorded,
                Room::estimate(&self.store.port(), self.profile.clone()).await?,
            ),
        };
        self.batch = Some(Batch::new(calls, admission, room));
        Ok(())
    }

    pub(super) fn has_calls(&self) -> bool {
        self.batch.as_ref().is_some_and(|b| b.has_calls())
    }

    pub(super) async fn dispatch(&mut self) -> Result<Option<Event>, RuntimeError> {
        let head = self.head().await?;
        let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let cancel = self.token()?;
        let batch = self.batch.as_mut().ok_or(MachineError::NoActiveTurn)?;
        let Group {
            calls,
            budget,
            bytes,
            images,
        } = match batch.next_group(active.stopping, |name| {
            self.profile
                .tools
                .get(name)
                .and_then(crate::Tool::parallel_group)
        })? {
            Dispatch::Skip(call) => {
                let done = call.not_started(crate::ToolError::Cancelled);
                return self.observe_tool(call, done).await.map(Some);
            }
            Dispatch::Run(group) => group,
        };
        let turn = active.turn;
        let compact = active.prompt == Some(PromptOrigin::User)
            && !active.compaction_scheduled()
            && self.profile.summarizer_available();
        let active_tools = calls
            .iter()
            .map(|(call, args)| {
                let label =
                    ion_session::transcript::tool_target(&call.tool, args, Some(&self.profile.cwd))
                        .map_or_else(
                            || call.tool.clone(),
                            |target| format!("{}: {target}", call.tool),
                        );
                ActiveTool {
                    occ: Some(call.occ),
                    ..ActiveTool::new(label)
                }
            })
            .collect();
        let live = LiveTail {
            active_tools,
            ..LiveTail::default()
        };

        let port = self.store.port();
        port.live(turn, live.clone()).await?;
        let (tx, rx) = watch::channel(live);
        let mut jobs: FuturesUnordered<_> = calls
            .into_iter()
            .enumerate()
            .map(|(i, (call, args))| {
                let mut ctx = self.tool_context(
                    &call,
                    turn,
                    compact,
                    cancel.child_token(),
                    budget,
                    head.model_context.clone(),
                );
                ctx.progress = Progress::new(&tx, i);
                let p = self.profile.clone();
                async move {
                    let mut done = if ctx.cancel.is_cancelled() {
                        call.not_started(crate::ToolError::Cancelled)
                    } else {
                        execution::run_scoped(p, &call, args, turn, ctx).await
                    };
                    let n = done.admit_images(images);
                    done.out.bound_view(bytes.saturating_sub(n));
                    (call, done)
                }
            })
            .collect();
        let mut updates = progress::Updates::new(rx, port, turn);
        let (results, recv) = mpsc::channel(1);
        self.work = Work::Tools {
            results: recv,
            join: tokio::spawn(async move {
                while let Some(result) = updates.until(jobs.next()).await {
                    // The last observation can advance the machine to another model call.
                    // Deliver it with the join, never while this group still owns work.
                    if jobs.is_empty() {
                        return Next::Tool(Box::new(Ok(result)));
                    }
                    let _ = results.send(result).await;
                }
                Next::Tool(Box::new(Err(MachineError::InvalidEvent(
                    "empty tool group".into(),
                ))))
            }),
        };
        Ok(None)
    }

    fn tool_context(
        &self,
        call: &Call,
        turn: TurnId,
        compact: bool,
        cancel: CancellationToken,
        budget: usize,
        context: Option<Arc<ion_ai::ModelContext>>,
    ) -> ToolContext {
        let mut ctx = ToolContext::new(self.profile.cwd.clone(), cancel, budget);
        ctx.policy = self.profile.policy.clone();
        if compact && call.tool == "compact" {
            ctx.compact = Some(Arc::default());
        }
        let port = self.store.port();
        let tracker = EffectTracker::new(port.clone(), ctx.cancel.clone());
        ctx.scope = Some(super::Scope {
            commands: self.commands.clone(),
            context,
            port,
            profile: self.profile.clone(),
            catalog: self
                .catalog
                .scoped(self.profile.tools.clone(), tracker.clone()),
            tracker,
            path: self.path.clone(),
            session: self.id.clone(),
            children: self.children.clone(),
            session_depth: self.depth,
            tool_depth: 0,
            turn,
            generation: call.generation,
            occ: call.occ,
            cancel: ctx.cancel.clone(),
            calls: Arc::default(),
            budget: Arc::new(Mutex::new(budget)),
            terminal: self.terminal.clone(),
        });
        ctx
    }
}
