use super::{
    Mode,
    budget::{Budget, recent_turns},
};
use crate::{
    CompactOutcome, RuntimeError, RuntimeProfile,
    actor::{envelope::Envelope, store::Port},
};
use ion_core::{
    AttemptId, CommitPlan, CompactionPlan, Entry, MachineError, Record, Seq,
    context::project_with_usage, plan_compaction, prepare_compaction_prefix, project_pruned,
    project_with_envelope,
};
use ion_wire::{ContextChange, ReplaySource, Request};
use std::{borrow::Cow, sync::Arc};

pub(super) struct Context<'a> {
    pub port: Port,
    pub profile: &'a Arc<RuntimeProfile>,
}

pub(super) struct Projection {
    pub req: Request,
    pub source: ReplaySource,
    pub change: Option<ContextChange>,
    pub estimated_bytes: usize,
    pub tokens: Option<u64>,
    pub pruned: bool,
    pub compact: bool,
}

impl Context<'_> {
    pub async fn project(
        &self,
        prune: Option<AttemptId>,
    ) -> Result<Option<Projection>, RuntimeError> {
        let cfg = self.profile.clone();
        let desired = cfg.model_context();
        self.port
            .call(move |s| {
                let (head, env) = s.envelope(desired)?;
                let a = head.active.ok_or(MachineError::NoActiveTurn)?;
                let envelope = env.bytes();
                let usage_since = s.usage_since(&env);
                let Envelope {
                    source,
                    mut req,
                    change,
                } = env;
                let records = attempt_context(s.context(), a.last_attempt_input_rev);
                let (out, tokens) = if let Some(attempt) = prune {
                    let Some((entry, out)) =
                        project_pruned(&records, attempt, &source, &cfg.context, envelope)
                    else {
                        return Ok(None);
                    };
                    s.commit(CommitPlan {
                        expected_rev: head.rev,
                        entries: vec![entry],
                    })?;
                    // Reported usage belongs to the original prefix, not the pruned request.
                    (out, None)
                } else if cfg.compaction.context_window.is_some() || cfg.compaction.hints {
                    let (out, usage) =
                        project_with_usage(&records, &source, &cfg.context, envelope, usage_since);
                    (out, Some(usage.tokens))
                } else {
                    (
                        project_with_envelope(&records, &source, &cfg.context, envelope),
                        None,
                    )
                };
                let over_tokens =
                    cfg.compaction
                        .context_window
                        .zip(tokens)
                        .is_some_and(|(win, n)| {
                            // Small local windows may be smaller than the default reserve.
                            let reserve = cfg.compaction.reserve_tokens.min(win / 4);
                            n > win.saturating_sub(reserve)
                        });
                let compact = cfg.compaction.enabled
                    && !a.compaction_scheduled()
                    && (out.needs_compaction || over_tokens);
                req.messages = out.messages;
                Ok(Some(Projection {
                    req,
                    source,
                    change,
                    estimated_bytes: out.estimated_bytes,
                    tokens,
                    pruned: a.context_pruned || prune.is_some(),
                    compact,
                }))
            })
            .await
    }

    pub async fn plan(
        &self,
        mode: &Mode,
        instructions: Option<String>,
    ) -> Result<Option<(CompactionPlan, Option<Entry>)>, RuntimeError> {
        let cfg = self.profile.clone();
        let desired = cfg.model_context();
        let forced = instructions.is_some() || !matches!(mode, Mode::BeforeModel(..));
        let overflow = mode.overflow();
        self.port
            .call(move |s| {
                let budget = Budget::new(s, desired, &cfg.context, overflow)?;
                let records = &budget.records;
                let mut context = cfg.context.clone();
                if overflow.is_some() {
                    context.max_input_bytes =
                        budget.limit.saturating_add(context.reply_reserve_bytes);
                }
                if forced {
                    context.keep_recent_turns = 0;
                } else if let Some(window) = cfg.compaction.context_window {
                    let reserve = cfg.compaction.reserve_tokens.min(window / 4);
                    let keep = cfg
                        .compaction
                        .keep_recent_tokens
                        .min(window.saturating_sub(reserve) / 2);
                    context.keep_recent_turns =
                        context.keep_recent_turns.max(recent_turns(records, keep));
                }
                let Some(plan) =
                    prepare_compaction_prefix(records, &context, instructions.as_deref())
                else {
                    return Ok(None);
                };
                let fallback =
                    plan_compaction(records, &budget.source, &context, budget.checkpoint);
                Ok(Some((plan, fallback)))
            })
            .await
    }

    pub async fn save(
        &self,
        summary: Option<Entry>,
        fallback: Option<Entry>,
        overflow: Option<AttemptId>,
    ) -> Result<Option<CompactOutcome>, RuntimeError> {
        let p = self.profile.clone();
        let desired = p.model_context();
        self.port
            .call(move |s| {
                let budget = Budget::new(s, desired, &p.context, overflow)?;
                let rev = budget.rev;
                let item = summary
                    .map(|e| (e, CompactOutcome::Compacted))
                    .into_iter()
                    .chain(fallback.map(|e| (e, CompactOutcome::LocalFallback)))
                    .find(|(entry, _)| budget.fits(entry));
                let Some((entry, outcome)) = item else {
                    return Ok(None);
                };
                s.commit(CommitPlan {
                    expected_rev: rev,
                    entries: vec![entry],
                })?;
                Ok(Some(outcome))
            })
            .await
    }
}

pub(super) fn attempt_context(records: &[Record], rev: Seq) -> Cow<'_, [Record]> {
    let included = |rec: &Record| {
        rec.seq <= rev
            || matches!(
                rec.entry,
                Entry::Compaction { .. }
                    | Entry::AuthorityUpdated { .. }
                    | Entry::ContextPruned { .. }
            )
    };
    if records.last().is_none_or(|rec| rec.seq <= rev) || records.iter().all(included) {
        Cow::Borrowed(records)
    } else {
        // The journal's input revision stays frozen across attempts to deliver the same request.
        Cow::Owned(
            records
                .iter()
                .filter(|rec| included(rec))
                .cloned()
                .collect(),
        )
    }
}
