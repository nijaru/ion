use super::{Mode, budget::Budget};
use crate::{
    CompactOutcome, RuntimeError, RuntimeProfile,
    actor::{envelope::Envelope, store::Port},
};
use ion_ai::{ContextChange, ReplaySource, Request};
use ion_session::{
    AttemptId, CommitPlan, CompactionPlan, Entry, MachineError, Record, Seq,
    context::{project_with_usage, recent_turns_within},
    plan_compaction, prepare_compaction_prefix, project_pruned, project_with_envelope,
};
use std::{borrow::Cow, sync::Arc};

pub(in crate::actor) struct Context<'a> {
    pub port: Port,
    pub profile: &'a Arc<RuntimeProfile>,
    pub hint: crate::actor::hints::Hint,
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
            .provider
            .supports_native_compaction(&source.model.model.0)
}

pub(in crate::actor) fn native_summary(
    records: &[Record],
    source: &ReplaySource,
    req: &Request,
) -> Option<ion_ai::NativeSummary> {
    let rec = records
        .iter()
        .rev()
        .find(|r| matches!(r.entry, Entry::Compaction { .. }))?;
    let Entry::Compaction {
        summary,
        proof: Some(proof),
        ..
    } = &rec.entry
    else {
        return None;
    };
    match proof.as_ref() {
        ion_ai::CheckpointProof::Signed(s) if s.source == *source => {
            Some(ion_ai::NativeSummary::Signed(ion_ai::SignedSummary {
                content: summary.clone(),
                proof: s.clone(),
            }))
        }
        ion_ai::CheckpointProof::Window(w)
            if w.source == *source && w.envelope == req.envelope_hash() && w.valid() =>
        {
            Some(ion_ai::NativeSummary::Window(w.clone()))
        }
        _ => None,
    }
}

pub(in crate::actor) struct Projection {
    pub req: Request,
    pub source: ReplaySource,
    pub change: Option<ContextChange>,
    pub estimated_bytes: usize,
    pub tokens: Option<u64>,
    pub pruned: bool,
    pub compact: bool,
    pub split: bool,
    pub hint: Option<crate::actor::hints::Receipt>,
}

impl Context<'_> {
    pub async fn project(
        &self,
        prune: Option<AttemptId>,
    ) -> Result<Option<Projection>, RuntimeError> {
        let cfg = self.profile.clone();
        let hint = self.hint.clone();
        let desired = cfg.model_context();
        self.port
            .call(move |s| {
                let (head, env) = s.envelope(desired, &cfg)?;
                let a = head.active.ok_or(MachineError::NoActiveTurn)?;
                let envelope = env.bytes();
                let usage_since = s.usage_since(&env);
                let Envelope {
                    source,
                    mut req,
                    change,
                } = env;
                let records = attempt_context(s.context(), a.last_attempt_input_rev);
                let (mut out, mut tokens) = if let Some(attempt) = prune {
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
                let receipt = hint.inject(&cfg, &mut out, &mut tokens);
                let over_tokens = cfg
                    .compaction
                    .input_tokens()
                    .zip(tokens)
                    .is_some_and(|(limit, n)| n > limit);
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
                    split: compact
                        && !a.context_pruned
                        && prune.is_none()
                        && ion_session::select_compaction_cut(s.context(), 0).is_none(),
                    hint: receipt,
                }))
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
                // Plan against the same frozen input and reset envelope as commit.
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
        overflow: Option<AttemptId>,
    ) -> Result<Option<CompactOutcome>, RuntimeError> {
        let p = self.profile.clone();
        let desired = p.model_context();
        self.port
            .call(move |s| {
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
                    expected_rev: rev,
                    entries,
                })?;
                Ok(Some(outcome))
            })
            .await
    }
}

pub(super) fn attempt_context(records: &[Record], rev: Seq) -> Cow<'_, [Record]> {
    if records.last().is_none_or(|rec| rec.seq <= rev) {
        return Cow::Borrowed(records);
    }
    // Later steering stays out of the frozen input, but a retry can still
    // depend on a checkpoint or authority change committed after that steer.
    let retained = |rec: &Record| {
        matches!(
            rec.entry,
            Entry::Compaction { .. } | Entry::AuthorityUpdated { .. } | Entry::ContextPruned { .. }
        )
    };
    let end = records.partition_point(|rec| rec.seq <= rev);
    let (prefix, later) = records.split_at(end);
    let Some(last) = later.iter().rposition(retained) else {
        return Cow::Borrowed(prefix);
    };
    let tail = &later[..=last];
    if tail.iter().all(retained) {
        return Cow::Borrowed(&records[..end + tail.len()]);
    }
    Cow::Owned(
        prefix
            .iter()
            .chain(tail.iter().filter(|r| retained(r)))
            .cloned()
            .collect(),
    )
}

#[test]
fn frozen_input_borrows_a_prefix_but_keeps_interleaved_retry_changes() {
    use ion_ai::{Message, Role};
    use ion_session::{TurnId, WallMs};

    let turn = TurnId(1);
    let steer = |n| Record {
        seq: Seq(n),
        entry: Entry::SteerAdmitted {
            turn,
            key: None,
            input: Message {
                role: Role::User,
                parts: Vec::new(),
            },
            wall_ms: WallMs(n),
        },
    };
    let prune = |n| Record {
        seq: Seq(n),
        entry: Entry::ContextPruned {
            turn,
            attempt: AttemptId(1),
            keep_from: Seq(1),
            summarize: true,
        },
    };
    let records = [steer(1), prune(2), steer(3), prune(4), steer(5)];
    let prefix = attempt_context(&records[..3], Seq(1));
    assert!(matches!(prefix, Cow::Borrowed(_)));
    assert_eq!(&*prefix, &records[..2]);
    let mixed = attempt_context(&records, Seq(1));
    assert_eq!(
        mixed.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [Seq(1), Seq(2), Seq(4)]
    );
}
