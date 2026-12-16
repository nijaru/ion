use super::{Destination, Prune, compact, has_calls};
use crate::{Entry, OccurrenceId, Record, Seq, TurnId};
use ion_wire::ContentPart;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Analysis<'a> {
    pub(super) results: BTreeMap<OccurrenceId, &'a Entry>,
    pub(super) splits: BTreeMap<Seq, Option<String>>,
    pub(super) pending: Option<TurnId>,
    boundary: Seq,
    settled: BTreeSet<TurnId>,
    cuts: BTreeMap<TurnId, (Seq, Seq, bool)>,
    recent: Option<TurnId>,
    latest: Option<Seq>,
    signed: Option<Seq>,
}

impl<'a> Analysis<'a> {
    pub(super) fn new(
        records: &'a [Record],
        target: Destination<'_>,
        keep_recent_turns: usize,
        covered: Seq,
        boundary: Seq,
        pending: Option<(TurnId, Seq)>,
    ) -> Self {
        let mut results = BTreeMap::new();
        let mut settled = BTreeSet::new();
        let mut cuts = BTreeMap::new();
        let mut signed_through = covered;
        let mut latest: Option<Seq> = None;
        let mut signed: Option<Seq> = None;
        let mut local_operator = false;
        for rec in records.iter().filter(|rec| rec.seq > covered) {
            match &rec.entry {
                Entry::OperatorStarted { call, .. } => local_operator = !call.include_in_context,
                Entry::ToolResult { occ, .. } if !local_operator => {
                    results.insert(*occ, &rec.entry);
                }
                Entry::TurnEnded { turn, .. } => {
                    if !local_operator && rec.seq < boundary {
                        settled.insert(*turn);
                    }
                    local_operator = false;
                }
                Entry::AssistantCommitted { msg, .. } if let Destination::Replay(t) = target => {
                    if msg
                        .parts
                        .iter()
                        .any(|part| matches!(part, ContentPart::Reasoning { sig: Some(_), .. }))
                    {
                        signed_through = rec.seq;
                    }
                    // Tracked here so projection needs no second reverse scan:
                    // both freeze at the compaction boundary (see below).
                    if rec.seq < boundary {
                        if has_calls(msg) {
                            latest = Some(rec.seq);
                        }
                        if msg.parts.iter().any(|part| {
                            matches!(part, ContentPart::Reasoning { sig: Some(_), .. } if t.accepts(part))
                        }) {
                            signed = Some(rec.seq);
                        }
                    }
                }
                Entry::ContextPruned {
                    turn,
                    keep_from,
                    summarize,
                    ..
                } if matches!(target, Destination::Replay(_)) => {
                    // A settled summary reads original evidence, not the lossy view
                    // frozen for a previous model attempt.
                    // Later signatures were made against this cut and must not move it.
                    let next = (*keep_from, signed_through, *summarize);
                    let cut = cuts.entry(*turn).or_insert(next);
                    if *keep_from > cut.0 {
                        *cut = next;
                    }
                }
                _ => {}
            }
        }
        if let Some((turn, keep_from)) = pending {
            cuts.insert(turn, (keep_from, signed_through, true));
        }
        let splits = cuts
            .iter()
            .filter(|(_, (_, _, summarize))| *summarize)
            .filter_map(|(&turn, &(keep, signed, _))| compact::split(records, turn, keep, signed))
            .flatten()
            .collect();
        // Count recent turns at the boundary so later turns cannot change the cached prefix.
        let recent = keep_recent_turns.checked_sub(1).and_then(|n| {
            settled
                .iter()
                .rev()
                .nth(n)
                .or_else(|| settled.first())
                .copied()
        });
        Self {
            results,
            splits,
            pending: pending.map(|(turn, _)| turn),
            boundary,
            settled,
            cuts,
            recent,
            latest,
            signed,
        }
    }

    pub(super) fn prune(&self, turn: &TurnId, seq: Seq) -> Prune {
        if self
            .cuts
            .get(turn)
            .is_some_and(|(keep, signed, _)| seq < *keep && seq >= *signed)
        {
            Prune::Active {
                pending: self.pending == Some(*turn),
            }
        } else if seq < self.boundary
            && self.settled.contains(turn)
            && self.recent.is_none_or(|first| *turn < first)
            && self.latest != Some(seq)
            && self.signed.is_none_or(|signed| seq > signed)
        {
            Prune::Settled
        } else {
            Prune::None
        }
    }
}
