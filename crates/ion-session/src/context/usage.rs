use ion_ai::{ReplaySource, StopReason, Usage};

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
        if let Some((_, i, tokens)) = out.usage_anchor.filter(|(seq, ..)| *seq > since) {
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
    recent_turns_within(records, target, limit, 0, usize::MAX).unwrap_or_default()
}

/// Choose a contiguous tail of settled exchanges for an automatic checkpoint.
/// The token target and preferred turn count yield to the space actually left
/// after the fixed request and active turn. None means even removing every
/// settled turn would leave no room for a checkpoint.
pub fn recent_turns_within(
    records: &[Record],
    target: &ReplaySource,
    tokens: u64,
    preferred: usize,
    available: usize,
) -> Option<usize> {
    let records = super::compact::uncovered(records);
    let mut turns = records.rsplit(|r| matches!(r.entry, Entry::TurnEnded { .. }));
    let active = turns.next().unwrap_or_default();
    let active = project(active, super::Destination::Replay(target), 0, None, None);
    // Leave half the remaining room for the checkpoint and further work.
    let capacity = available.checked_sub(size(&active.messages))? / 2;
    if capacity == 0 {
        return None;
    }
    if tokens == 0 && preferred == 0 {
        return Some(0);
    }
    let mut bytes = 1usize;
    let mut kept = 0usize;
    for turn in turns {
        let view = project(turn, super::Destination::Replay(target), 0, None, None);
        if view.messages.is_empty() {
            continue;
        }
        if kept >= preferred && tokens_for_bytes(bytes) >= tokens && kept != 0 {
            return Some(kept);
        }
        bytes = bytes.saturating_add(size(&view.messages).saturating_sub(1));
        if bytes > capacity {
            return Some(kept);
        }
        kept += 1;
    }
    Some(kept.saturating_sub(1))
}

pub fn tokens_for_bytes(bytes: usize) -> u64 {
    ((bytes as u128 * 2).div_ceil(7))
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(super) fn prefix_tokens(stop: &StopReason, usage: Option<Usage>) -> Option<u64> {
    let u = usage?;
    // Output alone is billable but says nothing about the size of the prompt.
    if u.input == 0 || matches!(stop, StopReason::ContentFilter | StopReason::Other(_)) {
        return None;
    }
    // Every adapter includes cache reads and writes in the input total.
    Some(u.input.saturating_add(u.output))
}
