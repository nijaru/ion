use std::sync::{Arc, Mutex};

use super::{
    EffectTracker, Progress, SessionActor,
    drive::Work,
    execution::{self, ToolDone},
    progress,
    store::Port,
};
use crate::{RuntimeError, RuntimeProfile, ToolContext};
use ion_session::{
    ActiveTool, ActiveTurnSummary, LiveTail, MachineError, OccurrenceId, PromptOrigin, ToolStatus,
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
                let target = active
                    .tool_facts(call.occ)
                    .and_then(|f| f.target(Some(&self.profile.cwd)));
                let label = target.map_or_else(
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
        let context = self.contexts(active, cancel.clone(), budget);
        for (i, mut call) in calls.into_iter().enumerate() {
            let info = call.info();
            let mut ctx = context(
                info.occ,
                active.tool_facts(info.occ).as_deref(),
                cancel.child_token(),
            );
            if compact && info.tool == "compact" {
                ctx.compact = Some(Arc::default());
            }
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

    // A peer can propose several calls over the lifetime of one prompt. Freeze
    // the same authority as a model batch, but give each call its own tracker.
    pub(super) fn contexts(
        &self,
        active: &ActiveTurnSummary,
        owner_cancel: CancellationToken,
        budget: usize,
    ) -> impl Fn(OccurrenceId, Option<&ion_session::ToolFacts>, CancellationToken) -> ToolContext + use<>
    {
        let port = self.store.port();
        let commands = self.commands.clone();
        let profile = self.profile.clone();
        let catalog = self.catalog.clone();
        let children_dir = self.children_dir.clone();
        let session = self.id.clone();
        let children = self.children.clone();
        let launches = self.delegations.tx.clone();
        let roster = self.delegations.roster();
        let address = self.membership.handle(&self.notices);
        let terminal = self.terminal.clone();
        let operator = active.is_operator();
        let session_depth = self.depth;
        let turn = active.turn;
        let generation = active.generation;
        move |occ, facts, cancel| {
            let mut ctx = ToolContext::new(profile.cwd.clone(), cancel.clone(), budget);
            ctx.policy = profile.policy.clone();
            let tracker = EffectTracker::new(port.clone(), cancel.clone());
            ctx.scope = Some(super::Scope {
                commands: commands.clone(),
                command: facts
                    .filter(|f| matches!(f, ion_session::ToolFacts::Command(_)))
                    .and_then(|f| f.target(None)),
                port: port.clone(),
                profile: profile.clone(),
                catalog: catalog.scoped(profile.tools.clone(), tracker.clone()),
                tracker,
                children_dir: children_dir.clone(),
                session: session.clone(),
                children: children.clone(),
                launches: launches.clone(),
                roster: roster.clone(),
                address: address.clone(),
                owner_cancel: owner_cancel.clone(),
                operator,
                session_depth,
                tool_depth: 0,
                turn,
                generation,
                occ,
                cancel,
                calls: Arc::default(),
                budget: Arc::new(Mutex::new(budget)),
                terminal: terminal.clone(),
            });
            ctx
        }
    }
}
