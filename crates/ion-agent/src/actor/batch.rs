use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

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
    batch_allowance,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

// Bound worker fan-out even when a provider emits a long run of tool calls.
const MAX_PARALLEL: usize = 16;

pub(super) struct Batch {
    calls: VecDeque<DispatchedCall>,
    admission: Admission,
    pub room: Room,
}

pub(super) struct Room {
    bytes: usize,
    images: usize,
}

impl Room {
    pub fn new(bytes: usize) -> Self {
        Self {
            bytes,
            images: crate::TOOL_IMAGE_BYTES,
        }
    }

    pub async fn estimate(port: &Port, p: Arc<RuntimeProfile>) -> Result<Self, RuntimeError> {
        let desired = p.model_context();
        port.call(move |s| {
            let (_, env) = s.envelope(desired, &p)?;
            let bytes = ion_session::context::estimate_with_recent(
                s.context(),
                &env.source,
                p.context.keep_recent_turns,
                env.bytes(),
            );
            Ok(Self::new(
                p.context
                    .max_input_bytes
                    .saturating_sub(p.context.reply_reserve_bytes)
                    .saturating_sub(bytes),
            ))
        })
        .await
    }

    pub async fn observe(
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
        self.bytes = self.bytes.saturating_sub(done.out.view_bytes());
        self.images = self.images.saturating_sub(done.out.image_bytes());
        let out = done.out;
        let complete = done.status != ToolStatus::Unknown && !out.raw_truncated;
        let artifact = if out.raw.is_some() || out.capture.is_some() {
            port.call(move |s| s.seal(out.raw, out.capture, complete))
                .await?
        } else {
            None
        };
        Ok(Event::ToolObserved {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            compact: done.compact,
            status: done.status,
            model_view: out.model_view,
            artifact,
            images: out.images,
            wall_ms: p.clock.now_wall(),
        })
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
            None if operator => (
                Admission::Operator,
                Room::new(crate::ToolOutput::VIEW_LIMIT),
            ),
            None => (
                Admission::Recorded,
                Room::estimate(&self.store.port(), self.profile.clone()).await?,
            ),
        };
        self.batch = Some(Batch {
            calls: calls.into(),
            admission,
            room,
        });
        Ok(())
    }

    pub(super) fn has_calls(&self) -> bool {
        self.batch.as_ref().is_some_and(|b| !b.calls.is_empty())
    }

    pub(super) async fn dispatch(&mut self) -> Result<(), RuntimeError> {
        let head = self.head().await?;
        let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let cancel = self.token()?;
        let batch = self.batch.as_mut().ok_or(MachineError::NoActiveTurn)?;
        let slots = batch.calls.len();
        let first = batch
            .calls
            .pop_front()
            .ok_or_else(|| MachineError::InvalidEvent("empty tool group".into()))?;
        let admission = batch.admission;
        if active.stopping {
            let (call, _) = describe(first, admission);
            let done = call.not_started(crate::ToolError::Cancelled);
            return self.complete_tool(call, done).await;
        }
        let group = |call: &DispatchedCall| {
            self.profile
                .tools
                .get(&call.tool)
                .and_then(crate::Tool::parallel_group)
        };
        let n = if let Some(key) = group(&first) {
            batch
                .calls
                .iter()
                .take(MAX_PARALLEL - 1)
                .take_while(|c| group(c) == Some(key))
                .count()
        } else {
            0
        };
        let calls: Vec<_> = std::iter::once(first)
            .chain(batch.calls.drain(..n))
            .collect();
        // Reserve output before dispatch; completion order must not decide what fits.
        let room = &batch.room;
        let budget = batch_allowance(room.bytes, slots, crate::ToolOutput::VIEW_LIMIT);
        let bytes = room.bytes / slots;
        let images = (room.images / slots).min(bytes);
        let turn = active.turn;
        let compact = active.prompt == Some(PromptOrigin::User)
            && !active.compaction_scheduled()
            && self.profile.summarizer_available();
        let active_tools = calls
            .iter()
            .map(|call| {
                let label = ion_session::transcript::tool_target(
                    &call.tool,
                    &call.args,
                    Some(&self.profile.cwd),
                )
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
            .map(|(i, call)| {
                let (call, args) = describe(call, admission);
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
        Ok(())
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

fn describe(call: DispatchedCall, admission: Admission) -> (Call, serde_json::Value) {
    (
        Call {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            admission: if call.retry {
                Admission::Retry
            } else {
                admission
            },
        },
        call.args,
    )
}
