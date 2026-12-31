use super::{Envelope, Hint, HintReceipt, Room};
use ion_ai::{ContextChange, ReplaySource, Request};
use ion_session::{
    ActiveTurnSummary, ContextConfig, Entry, Record, Seq,
    context::{RetryBudget, project_pruned_with, project_with_usage},
    project_with_envelope,
};
use std::borrow::Cow;

pub struct ContextPolicy<'a> {
    pub context: &'a ContextConfig,
    pub enabled: bool,
    pub hints: bool,
    pub context_window: Option<u64>,
    pub reserve_tokens: u64,
}

pub(crate) struct InputBudget {
    pub tool_room: Room,
    pub over_limit: bool,
}

impl ContextPolicy<'_> {
    // Small local windows can be smaller than the configured reply reserve.
    fn input_tokens(&self, window: u64) -> u64 {
        window - self.reserve_tokens.min(window / 4)
    }

    /// A cut invalidates measured usage. The replacement must fit both
    /// the portable byte ceiling and the next request's token estimate.
    pub fn checkpoint_bytes(&self, overflow: Option<RetryBudget>) -> usize {
        let mut limit = self.context.input_bytes();
        if let Some(window) = self.context_window {
            limit = limit.min(ion_session::context::bytes_for_tokens(
                self.input_tokens(window),
            ));
        }
        if let Some(budget) = overflow {
            limit = limit.min(budget.original_bytes.saturating_sub(1));
        }
        limit
    }

    /// The compaction threshold reserves the reply; it isn't the full window.
    /// Let a batch share up to one small observation from that reserve so a
    /// full page can still be followed by a cursor or mutation receipt.
    pub(crate) fn budget(&self, bytes: usize, tokens: Option<u64>) -> InputBudget {
        use ion_session::context::{bytes_for_tokens, tokens_for_bytes};
        let (remaining, capacity) = match self.context_window {
            Some(window) => {
                let limit = self.input_tokens(window);
                // A cut invalidates reported usage, never the model window.
                let used = tokens.unwrap_or_else(|| tokens_for_bytes(bytes));
                (
                    limit.checked_sub(used).map(bytes_for_tokens),
                    bytes_for_tokens(window.saturating_sub(used)),
                )
            }
            None => {
                let free = self.context.max_input_bytes.saturating_sub(bytes);
                (self.context.input_bytes().checked_sub(bytes), free)
            }
        };
        let allowance = remaining.unwrap_or_default().max(capacity.min(512));
        InputBudget {
            tool_room: Room::new(allowance),
            over_limit: remaining.is_none(),
        }
    }
}

pub fn native_summary(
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

pub struct Projection {
    pub req: Request,
    pub source: ReplaySource,
    pub change: Option<ContextChange>,
    pub room: Room,
    pub input_bytes: usize,
    pub tokens: Option<u64>,
    pub image_required: bool,
    pub pruned: bool,
    pub compact: bool,
    pub split: bool,
    pub hint: Option<HintReceipt>,
}

impl Envelope {
    /// Project only the attempt's input. If pruning is needed the returned
    /// entry must commit at this snapshot's revision before using the request.
    pub fn project(
        mut self,
        records: &[Record],
        a: &ActiveTurnSummary,
        cfg: &ContextPolicy<'_>,
        usage_since: Seq,
        prune: Option<RetryBudget>,
        hint: &Hint,
    ) -> Option<(Projection, Option<Entry>)> {
        let mut pruning = None;
        let frozen = attempt_context(records, a.last_attempt_input_rev);
        let (mut out, mut tokens) = if let Some(budget) = prune {
            let (entry, out) = project_pruned_with(
                &frozen,
                budget,
                &self.source.clone(),
                cfg.context,
                |answers| self.rebase(&frozen, answers),
            )?;
            pruning = Some(entry);
            // Reported usage belongs to the original prefix, not the pruned request.
            let tokens = cfg
                .context_window
                .map(|_| ion_session::context::tokens_for_bytes(out.estimated_bytes));
            (out, tokens)
        } else if cfg.context_window.is_some() {
            let (out, usage) = project_with_usage(
                &frozen,
                &self.source,
                cfg.context,
                self.bytes(),
                usage_since,
            );
            (out, Some(usage.tokens))
        } else {
            (
                project_with_envelope(&frozen, &self.source, cfg.context, self.bytes()),
                None,
            )
        };
        // Compare the same projection on both sides, before optional hints.
        let input_bytes = out.estimated_bytes;
        // A newly fitting command reminder could cost more than the cut saved.
        let receipt = if prune.is_some() {
            None
        } else {
            hint.inject(cfg, &mut out, &mut tokens)
        };
        let budget = cfg.budget(out.estimated_bytes, tokens);
        let compact = cfg.enabled && !a.compaction_scheduled() && budget.over_limit;
        let Envelope {
            source,
            mut req,
            change,
            ..
        } = self;
        req.messages = out.messages;
        Some((
            Projection {
                req,
                source,
                change,
                room: budget.tool_room,
                input_bytes,
                tokens,
                image_required: a.user_prompt() == Some(ion_session::UserPrompt::RequireImage),
                pruned: a.context_pruned || prune.is_some(),
                compact,
                split: compact
                    && !a.context_pruned
                    && prune.is_none()
                    && ion_session::select_compaction_cut(records, 0).is_none(),
                hint: receipt,
            },
            pruning,
        ))
    }
}

pub fn attempt_context(records: &[Record], rev: Seq) -> Cow<'_, [Record]> {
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
    use ion_session::{AttemptId, TurnId, WallMs};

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
