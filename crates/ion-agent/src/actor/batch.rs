use std::sync::{Arc, Mutex};

use super::{
    EffectTracker, Progress, SessionActor,
    drive::Work,
    execution::{self, Call, ToolDone},
    progress,
    store::Port,
};
use crate::{RuntimeError, RuntimeProfile, ToolContext};
use ion_session::{
    ActiveTool, ActiveTurnSummary, LiveTail, MachineError, PromptOrigin, ToolStatus,
};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::sync::CancellationToken;

use crate::turn::{Group, Observation, Room};

impl Room {
    pub(super) async fn estimate(
        port: &Port,
        p: Arc<RuntimeProfile>,
    ) -> Result<Self, RuntimeError> {
        let desired = p.model_context();
        port.call(move |s| {
            let (head, env) = s.envelope(desired, &p)?;
            let limit = p.compaction.input_tokens();
            // Without a window we need the full byte estimate, not just the
            // unmeasured suffix after the last provider usage report.
            let since = if limit.is_some() {
                s.usage_since(&env)
            } else {
                head.rev
            };
            let usage = ion_session::estimate_context_tokens(
                s.context(),
                &env.source,
                &p.context,
                env.bytes(),
                since,
            );
            Ok(Self::remaining(
                &p.context,
                usage.estimated_bytes,
                limit.map(|n| (n, usage.tokens)),
            )
            .unwrap_or_else(|| Self::new(0)))
        })
        .await
    }
}

impl ToolDone {
    pub(super) async fn seal_observation(
        self,
        port: &Port,
        cleanup: &mut Vec<String>,
    ) -> Result<Observation, RuntimeError> {
        cleanup.extend(self.cleanup);
        let out = self.out;
        let complete = self.status != ToolStatus::Unknown && !out.raw_truncated;
        let artifact = if out.raw.is_some() || out.capture.is_some() {
            port.commit(move |s| s.seal(out.raw, out.capture, complete))
                .await?
        } else {
            None
        };
        Ok(Observation {
            compact: self.compact,
            scratch: out.scratch,
            status: self.status,
            model_view: out.model_view,
            truncated: out.truncated,
            evidence: out.evidence,
            artifact,
            images: out.images,
        })
    }
}

impl SessionActor {
    pub(super) async fn launch(&mut self, group: Group) -> Result<(), RuntimeError> {
        let head = self.head().await?;
        let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
        let cancel = self.token()?;
        let Group { calls, budget } = group;
        let turn = active.turn;
        let compact = active.prompt == Some(PromptOrigin::User)
            && !active.compaction_scheduled()
            && self.profile.summarizer_available();
        let active_tools = calls
            .iter()
            .map(|job| {
                let call = job.info();
                let args = job.args();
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
        let mut jobs = JoinSet::new();
        for (i, mut call) in calls.into_iter().enumerate() {
            let mut ctx = self.tool_context(
                &call,
                active,
                compact,
                &cancel,
                budget,
                head.model_context.clone(),
            );
            if call.info().tool == "codemode" {
                ctx.scratch = Some(head.scratch.clone());
            }
            ctx.progress = Progress::new(&tx, i);
            let p = self.profile.clone();
            jobs.spawn(async move {
                let done = if ctx.cancel.is_cancelled() {
                    ToolDone::not_started(call.info(), crate::ToolError::Cancelled)
                } else {
                    let args = call.take_args();
                    execution::run_scoped(p, call.info(), args, turn, ctx).await
                };
                (call, done)
            });
        }
        self.work = Work::Tools {
            jobs,
            updates: progress::Updates::new(rx, port, turn),
        };
        Ok(())
    }

    fn tool_context(
        &self,
        job: &Call,
        active: &ActiveTurnSummary,
        compact: bool,
        owner_cancel: &CancellationToken,
        budget: usize,
        context: Option<Arc<ion_ai::ModelContext>>,
    ) -> ToolContext {
        let call = job.info();
        let mut ctx =
            ToolContext::new(self.profile.cwd.clone(), owner_cancel.child_token(), budget);
        ctx.policy = self.profile.policy.clone();
        if compact && call.tool == "compact" {
            ctx.compact = Some(Arc::default());
        }
        let port = self.store.port();
        let tracker = EffectTracker::new(port.clone(), ctx.cancel.clone());
        ctx.scope = Some(super::Scope {
            commands: self.commands.clone(),
            model_bash: (!active.is_operator() && call.tool == "bash").then(|| {
                ion_session::transcript::tool_target(&call.tool, job.args(), None)
                    .unwrap_or_else(|| call.tool.clone())
            }),
            context,
            port,
            profile: self.profile.clone(),
            catalog: self
                .catalog
                .scoped(self.profile.tools.clone(), tracker.clone()),
            tracker,
            children_dir: self.children_dir.clone(),
            session: self.id.clone(),
            children: self.children.clone(),
            launches: self.delegations.tx.clone(),
            roster: self.delegations.roster(),
            address: self.membership.handle(&self.notices),
            owner_cancel: owner_cancel.clone(),
            operator: active.is_operator(),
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
}
