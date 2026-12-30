use super::{Mode, budget::Budget};
use crate::{
    CompactOutcome, RuntimeError, RuntimeProfile,
    actor::store::Port,
    turn::{ContextPolicy, Hint, Projection},
};
use ion_ai::{ReplaySource, Request};
use ion_session::{
    CommitPlan, CompactionPlan, Entry, MachineError,
    context::{RetryBudget, recent_turns_within},
    plan_compaction, prepare_compaction_prefix,
};
use std::sync::Arc;

pub(in crate::actor) struct Context<'a> {
    pub port: Port,
    pub profile: &'a Arc<RuntimeProfile>,
    pub hint: Hint,
    pub commands: &'a crate::actor::commands::Commands,
}

pub(super) struct Prepared {
    pub plan: CompactionPlan,
    pub keep_recent_turns: usize,
    pub native: Option<Request>,
}

pub(in crate::actor) fn supports_native(cfg: &RuntimeProfile, source: &ReplaySource) -> bool {
    source.scope.is_some()
        && source.api.is_some()
        && cfg
            .backend
            .provider()
            .is_some_and(|p| p.supports_native_compaction(&source.model.model.0))
}

impl Context<'_> {
    pub async fn project(
        &self,
        prune: Option<RetryBudget>,
    ) -> Result<Option<Projection>, RuntimeError> {
        let cfg = self.profile.clone();
        let mut hint = self.hint.clone();
        let commands = self.commands.clone();
        let desired = cfg.model_context();
        self.port
            .commit(move |s| {
                let (head, env) = s.envelope(desired, &cfg)?;
                let a = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
                let policy = ContextPolicy {
                    context: &cfg.context,
                    enabled: cfg.compaction.enabled,
                    hints: cfg.compaction.hints,
                    context_window: cfg.compaction.context_window,
                    input_tokens: cfg.compaction.input_tokens(),
                };
                if let Some(tool) = env
                    .req
                    .tools
                    .iter()
                    .find(|t| cfg.tools.command_controls(&t.name))
                {
                    hint.reminder = commands.reminder(s.context(), &cfg.policy, &tool.name);
                }
                let usage_since = s.usage_since(&env);
                let Some((projection, pruning)) =
                    env.project(s.context(), a, &policy, usage_since, prune, &hint)
                else {
                    return Ok(None);
                };
                if let Some(entry) = pruning {
                    s.commit(CommitPlan::new(&head, vec![entry]))?;
                }
                Ok(Some(projection))
            })
            .await
    }

    pub(super) async fn plan(
        &self,
        mode: &Mode,
        instructions: Option<String>,
    ) -> Result<Option<Prepared>, RuntimeError> {
        let cfg = self.profile.clone();
        let mode_overflow = mode.overflow();
        let forced = instructions.is_some() || !matches!(mode, Mode::BeforeModel);
        self.port
            .call(move |s| {
                // Retain a tail that fits the destination after reset. The summary
                // request has its own budget, independent of the retained tail.
                let budget = Budget::new(s, cfg.model_context(), &cfg, mode_overflow)?;
                let records = &budget.records;
                let mut context = cfg.context.clone();
                context.keep_recent_turns = if forced {
                    0
                } else {
                    let Some(keep) = recent_turns_within(
                        records,
                        &budget.source,
                        cfg.compaction
                            .context_window
                            .map_or(0, |_| cfg.compaction.keep_recent_tokens),
                        context.keep_recent_turns,
                        budget.limit.saturating_sub(budget.checkpoint),
                    ) else {
                        return Ok(None);
                    };
                    keep
                };
                let keep_recent_turns = context.keep_recent_turns;
                if instructions.is_none()
                    && mode_overflow.is_none()
                    && cfg.compaction.summarizer.is_none()
                    && supports_native(&cfg, &budget.source)
                {
                    let (_, env) = s.envelope(cfg.model_context(), &cfg)?;
                    let mut req = env.req;
                    // A history delta may belong to the retained tail. Never
                    // move it into the summarized prefix or change its position.
                    if (budget.source.api != Some(ion_ai::WireFormat::Responses)
                        || req.inactive_tools.is_empty())
                        && req.tool_history.as_ref().is_none_or(Vec::is_empty)
                        && req
                            .settings_history
                            .as_ref()
                            .is_none_or(|h| h.systems.is_empty() && h.efforts.is_empty())
                    {
                        req.cache_retention = cfg.cache_retention;
                        return Ok(ion_session::context::prepare_native_prefix(
                            records,
                            &context,
                            &budget.source,
                            cfg.context.keep_recent_turns,
                        )
                        .map(|plan| Prepared {
                            plan,
                            keep_recent_turns,
                            native: Some(req),
                        }));
                    }
                }
                Ok(
                    prepare_compaction_prefix(records, &context, instructions.as_deref()).map(
                        |plan| Prepared {
                            plan,
                            keep_recent_turns,
                            native: None,
                        },
                    ),
                )
            })
            .await
    }

    pub(super) async fn save(
        &self,
        summary: Option<super::Summary>,
        keep_recent_turns: usize,
        overflow: Option<RetryBudget>,
    ) -> Result<Option<CompactOutcome>, RuntimeError> {
        let p = self.profile.clone();
        let desired = p.model_context();
        self.port
            .commit(move |s| {
                let budget = Budget::new(s, desired, &p, overflow)?;
                let rev = budget.rev;
                let local = || {
                    let mut cfg = p.context.clone();
                    cfg.keep_recent_turns = keep_recent_turns;
                    cfg.max_input_bytes = budget.limit.saturating_add(cfg.reply_reserve_bytes);
                    plan_compaction(&budget.records, &budget.source, &cfg, budget.checkpoint)
                };
                let item = summary
                    .and_then(|summary| {
                        let entry = match summary {
                            super::Summary::Text(entry) => entry,
                            super::Summary::Window(window) => {
                                // A window has no readable summary. Derive a portable
                                // checkpoint from the same settled cut without a second call.
                                let mut entry = local()?;
                                let Entry::Compaction {
                                    proof,
                                    local_fallback,
                                    ..
                                } = &mut entry
                                else {
                                    return None;
                                };
                                *local_fallback = false;
                                *proof = Some(Box::new(ion_ai::CheckpointProof::Window(window)));
                                entry
                            }
                        };
                        budget
                            .replacement(entry)
                            .map(|entries| (entries, CompactOutcome::Compacted))
                    })
                    .or_else(|| {
                        local()
                            .and_then(|entry| budget.replacement(entry))
                            .map(|entries| (entries, CompactOutcome::LocalFallback))
                    });
                let Some((entries, outcome)) = item else {
                    return Ok(None);
                };
                s.commit(CommitPlan {
                    session: budget.session,
                    expected_rev: rev,
                    entries,
                })?;
                Ok(Some(outcome))
            })
            .await
    }
}
