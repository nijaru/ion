use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use super::{
    EffectTracker, Progress, progress,
    store::Port,
    work::{self, Call, ToolDone},
};
use crate::{CatalogHandle, RuntimeError, RuntimeProfile, ToolContext};
use futures_util::{StreamExt, stream::FuturesUnordered};
use ion_core::{
    ActiveTool, ActiveTurnSummary, DispatchedCall, Event, LiveTail, MachineError, PromptOrigin,
    SessionId, ToolStatus, TurnId, batch_allowance,
};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

pub(super) struct Batch {
    pub port: Port,
    pub id: SessionId,
    pub path: Option<PathBuf>,
    pub profile: Arc<RuntimeProfile>,
    pub catalog: CatalogHandle,
    pub children: Arc<Semaphore>,
    pub depth: u8,
    pub terminal: watch::Sender<Option<RuntimeError>>,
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

    pub async fn estimate(
        port: &Port,
        p: Arc<RuntimeProfile>,
        id: &SessionId,
    ) -> Result<Self, RuntimeError> {
        let envelope = p.envelope(id);
        port.call(move |s| {
            let bytes = s.estimate_request_bytes(&p, envelope);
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
        self.bytes = self.bytes.saturating_sub(work::view_bytes(&done.out));
        self.images = self.images.saturating_sub(work::image_bytes(&done.out));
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

pub(super) struct Group<F> {
    jobs: FuturesUnordered<F>,
    updates: progress::Updates,
}

impl<F: Future<Output = (Call, ToolDone)>> Group<F> {
    pub async fn next(&mut self) -> Result<(Call, ToolDone), MachineError> {
        self.updates
            .until(self.jobs.next())
            .await
            .ok_or_else(|| MachineError::InvalidEvent("tool group already drained".into()))
    }

    pub fn finished(&self) -> bool {
        self.jobs.is_empty()
    }

    pub async fn drain(&mut self) {
        while self.jobs.next().await.is_some() {}
    }
}

impl Batch {
    // Reserve output before dispatch; completion order must not decide what fits.
    pub async fn group(
        &self,
        queue: &mut VecDeque<DispatchedCall>,
        active: &ActiveTurnSummary,
        room: &Room,
        cancel: CancellationToken,
        approved: bool,
    ) -> Result<Group<impl Future<Output = (Call, ToolDone)> + Send + use<>>, RuntimeError> {
        let slots = queue.len();
        let first = queue
            .pop_front()
            .ok_or_else(|| MachineError::InvalidEvent("empty tool group".into()))?;
        let parallel = |call: &DispatchedCall| {
            self.profile
                .tools
                .get(&call.tool)
                .is_some_and(crate::Tool::parallel)
        };
        let n = if parallel(&first) {
            queue.iter().take_while(|c| parallel(c)).count()
        } else {
            0
        };
        let calls: Vec<_> = std::iter::once(first).chain(queue.drain(..n)).collect();
        let budget = batch_allowance(room.bytes, slots, work::CAP);
        let bytes = room.bytes / slots;
        let images = (room.images / slots).min(bytes);
        let turn = active.turn;
        let compact = active.prompt == Some(PromptOrigin::User)
            && !active.compaction_scheduled()
            && self.profile.summarizer_available();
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

        self.port.live(turn, live.clone()).await?;
        let (tx, rx) = watch::channel(live);
        let jobs: FuturesUnordered<_> = calls
            .into_iter()
            .enumerate()
            .map(|(i, call)| {
                let (call, args) = describe(call, active.is_operator());
                let mut ctx = self.tool_context(&call, turn, compact, cancel.child_token(), budget);
                ctx.progress = Progress::new(&tx, i);
                let p = self.profile.clone();
                async move {
                    let mut done = if ctx.cancel.is_cancelled() {
                        ToolDone::skipped()
                    } else {
                        work::run_scoped(p, &call, args, turn, ctx, approved).await
                    };
                    let n = done.admit_images(images);
                    work::bound(&mut done.out, bytes.saturating_sub(n));
                    (call, done)
                }
            })
            .collect();
        Ok(Group {
            jobs,
            updates: progress::Updates {
                rx,
                port: self.port.clone(),
                turn,
                next: tokio::time::Instant::now(),
            },
        })
    }

    fn tool_context(
        &self,
        call: &Call,
        turn: TurnId,
        compact: bool,
        cancel: CancellationToken,
        budget: usize,
    ) -> ToolContext {
        let mut ctx = ToolContext::new(self.profile.cwd.clone(), cancel, budget);
        ctx.policy = self.profile.policy.clone();
        if compact && call.tool == "compact" {
            ctx.compact = Some(Arc::default());
        }
        let port = self.port.clone();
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
pub(super) fn describe(call: DispatchedCall, operator: bool) -> (Call, serde_json::Value) {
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
