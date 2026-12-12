use super::{
    Mode,
    budget::{self, fits, recent_turns},
};
use crate::{CompactOutcome, RuntimeError, RuntimeProfile, actor::store::Port};
use ion_core::{
    AttemptId, CommitPlan, CompactionPlan, Entry, MachineError, ProjectedContext, Record, Seq,
    SessionId, context::project_with_usage, plan_compaction, prepare_compaction_prefix,
    project_pruned, project_with_envelope,
};
use std::{borrow::Cow, sync::Arc};

pub(in crate::actor) struct Context<'a> {
    pub port: Port,
    pub profile: &'a Arc<RuntimeProfile>,
    pub id: &'a SessionId,
}

pub(in crate::actor) struct Projection {
    pub out: ProjectedContext,
    pub tokens: Option<u64>,
    pub pruned: bool,
    pub compact: bool,
}

impl Context<'_> {
    pub async fn project(&self) -> Result<Projection, RuntimeError> {
        let p = self.profile;
        let cfg = p.clone();
        let envelope = cfg.envelope(self.id);
        let (out, tokens, pruned, scheduled) = self
            .port
            .call(move |s| {
                let head = s.journal().head()?;
                let a = head.active.ok_or(MachineError::NoActiveTurn)?;
                let records = attempt_context(s.context(), a.last_attempt_input_rev);
                let target = cfg.replay_source();
                let (out, tokens) =
                    if cfg.compaction.context_window.is_some() || cfg.compaction.hints {
                        let (out, usage) =
                            project_with_usage(&records, &target, &cfg.context, envelope);
                        (out, Some(usage.tokens))
                    } else {
                        (
                            project_with_envelope(&records, &target, &cfg.context, envelope),
                            None,
                        )
                    };
                Ok((out, tokens, a.context_pruned, a.compaction_scheduled()))
            })
            .await?;
        let window = p.compaction.context_window;
        let over_tokens = window.zip(tokens).is_some_and(|(win, n)| {
            // Keep small local context windows usable even when default reserve_tokens exceeds win.
            let reserve = p.compaction.reserve_tokens.min(win / 4);
            n > win.saturating_sub(reserve)
        });
        let compact = p.compaction.enabled && !scheduled && (out.needs_compaction || over_tokens);
        Ok(Projection {
            out,
            tokens,
            pruned,
            compact,
        })
    }

    pub async fn prune(
        &self,
        attempt: AttemptId,
    ) -> Result<Option<ProjectedContext>, RuntimeError> {
        let p = self.profile.clone();
        let envelope = p.envelope(self.id);
        self.port
            .call(move |s| {
                let head = s.journal().head()?;
                let a = head.active.ok_or(MachineError::NoActiveTurn)?;
                let records = attempt_context(s.context(), a.last_attempt_input_rev);
                let Some((entry, out)) =
                    project_pruned(&records, attempt, &p.replay_source(), &p.context, envelope)
                else {
                    return Ok(None);
                };
                s.commit(CommitPlan {
                    expected_rev: head.rev,
                    entries: vec![entry],
                })?;
                Ok(Some(out))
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
