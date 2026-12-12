use super::{
    Mode,
    budget::{self, fits, recent_turns},
};
use crate::{CompactOutcome, RuntimeError, RuntimeProfile, actor::store::Port};
use ion_core::{
    AttemptId, CommitPlan, CompactionPlan, Entry, MachineError, Record, Seq, SessionId,
    context::project_with_usage, plan_compaction, prepare_compaction_prefix, project_pruned,
    project_with_envelope,
};
use ion_wire::{ContextChange, ReplaySource, Request};
use std::{borrow::Cow, sync::Arc};

pub(super) struct Context<'a> {
    pub port: Port,
    pub profile: &'a Arc<RuntimeProfile>,
    pub id: &'a SessionId,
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
        let id = self.id.0.clone();
        self.port
            .call(move |s| {
                let head = s.journal().head()?;
                let a = head.active.ok_or(MachineError::NoActiveTurn)?;
                let (context, change) = desired
                    .reconcile(head.model_context.as_deref())
                    .ok_or_else(|| {
                        RuntimeError::InvalidConfig("inconsistent model context".into())
                    })?;
                let source = context.source.clone();
                let history = s.tool_history(&context, change.as_ref());
                let mut req = context.request(id, history);
                let envelope = crate::profile::envelope_bytes(&req);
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
                        project_with_usage(&records, &source, &cfg.context, envelope);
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
        let envelope = cfg.envelope(self.id);
        let forced = instructions.is_some() || !matches!(mode, Mode::BeforeModel(..));
        let overflow = matches!(mode, Mode::Overflow(..));
        self.port
            .call(move |s| {
                let snapshot = if overflow {
                    let active = s
                        .journal()
                        .head()?
                        .active
                        .ok_or(MachineError::NoActiveTurn)?;
                    attempt_context(s.context(), active.last_attempt_input_rev)
                } else {
                    Cow::Borrowed(s.context())
                };
                let records = snapshot.as_ref();
                let mut context = cfg.context.clone();
                if overflow {
                    context.max_input_bytes = budget::limit(records, &cfg, envelope, true)
                        .saturating_add(context.reply_reserve_bytes);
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
                let fallback = plan_compaction(records, &cfg.replay_source(), &context, envelope);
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
        let envelope = p.envelope(self.id);
        self.port
            .call(move |s| {
                let head = s.journal().head()?;
                let rev = head.rev;
                let records = match overflow {
                    Some(_) => attempt_context(
                        s.context(),
                        head.active
                            .ok_or(MachineError::NoActiveTurn)?
                            .last_attempt_input_rev,
                    ),
                    None => Cow::Borrowed(s.context()),
                };
                let limit = budget::limit(&records, &p, envelope, overflow.is_some());
                let item = summary
                    .map(|e| (e, CompactOutcome::Compacted))
                    .into_iter()
                    .chain(fallback.map(|e| (e, CompactOutcome::LocalFallback)))
                    .find(|(entry, _)| fits(&records, &p, envelope, rev, entry, limit, overflow));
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

fn attempt_context(records: &[Record], rev: Seq) -> Cow<'_, [Record]> {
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
