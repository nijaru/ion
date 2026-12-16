use ion_wire::{ReplaySource, StopReason, Usage};

use crate::{Entry, Record, Seq};

use super::{ContextConfig, Projection, latest_compaction, project, size};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub tokens: u64,
    pub from_usage: bool,
    pub estimated_bytes: usize,
}

/// Uses reported usage for an unchanged prefix, then estimates the trailing messages.
/// Pass `Seq(0)` for a complete journal, or the last omitted context change for
/// a projection index. Use the current revision for an unsent envelope change.
pub fn estimate_context_tokens(
    records: &[Record],
    target: &ReplaySource,
    cfg: &ContextConfig,
    envelope_bytes: usize,
    usage_since: Seq,
) -> ContextUsage {
    let out = project(
        records,
        super::Destination::Replay(target),
        cfg.keep_recent_turns,
        latest_compaction(records),
        None,
    );
    estimate(&out, usage_since, || {
        size(&out.messages).saturating_add(envelope_bytes)
    })
}

pub(super) fn estimate(
    out: &Projection<'_>,
    since: Seq,
    bytes: impl FnOnce() -> usize,
) -> ContextUsage {
    let (tokens, bytes, from_usage) =
        if let Some((_, i, tokens)) = out.usage.filter(|(seq, ..)| *seq > since) {
            let rest = &out.messages[i..];
            (tokens, if rest.is_empty() { 0 } else { size(rest) }, true)
        } else {
            (0, bytes(), false)
        };
    ContextUsage {
        tokens: tokens.saturating_add(tokens_for_bytes(bytes)),
        from_usage,
        estimated_bytes: bytes,
    }
}

/// Largest request that fits the local estimate after a context reset.
pub fn bytes_for_tokens(tokens: u64) -> usize {
    (u128::from(tokens) * 7 / 2)
        .try_into()
        .unwrap_or(usize::MAX)
}

/// Keep whole settled turns up to the target, leaving at least one for the summary.
/// Count the projected messages, not private reasoning or hidden operator output.
pub fn recent_turns(records: &[Record], target: &ReplaySource, limit: u64) -> usize {
    if limit == 0 {
        return 0;
    }
    let records = super::compact::uncovered(records);
    let mut bytes = 1usize;
    let mut kept = 0usize;
    // The first reverse split is the unfinished tail, not a settled turn.
    for turn in records
        .rsplit(|r| matches!(r.entry, Entry::TurnEnded { .. }))
        .skip(1)
    {
        let view = project(turn, super::Destination::Replay(target), 0, None, None);
        if view.messages.is_empty() {
            continue;
        }
        if tokens_for_bytes(bytes) >= limit && kept != 0 {
            return kept;
        }
        bytes = bytes.saturating_add(size(&view.messages).saturating_sub(1));
        kept += 1;
    }
    kept.saturating_sub(1)
}

fn tokens_for_bytes(bytes: usize) -> u64 {
    ((bytes as u128 * 2).div_ceil(7))
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(super) fn reported(stop: &StopReason, usage: Option<Usage>) -> Option<u64> {
    let u = usage.filter(|_| !matches!(stop, StopReason::ContentFilter | StopReason::Other(_)))?;
    // Usage.input already includes cache_read and cache_write across all wire adapters.
    let input = u.input.max(u.cache_read.saturating_add(u.cache_write));
    let tokens = input.saturating_add(u.output);
    (tokens > 0).then_some(tokens)
}
