use ion_core::{AttemptId, Entry, Record, Seq, project_pruned};
use ion_wire::Message;

use crate::RuntimeProfile;

// A provider overflow can occur below our estimate of its window. Retrying must
// shrink the rejected request, not just fit the configured limit.
pub(super) fn limit(
    records: &[Record],
    p: &RuntimeProfile,
    envelope: usize,
    overflow: bool,
) -> usize {
    let limit = p
        .context
        .max_input_bytes
        .saturating_sub(p.context.reply_reserve_bytes);
    if !overflow {
        return limit;
    }
    let rejected = ion_core::context::estimate_with_recent(
        records,
        &p.replay_source(),
        p.context.keep_recent_turns,
        envelope,
    );
    limit.min(rejected.saturating_sub(1))
}

pub(in crate::actor) fn fits(
    records: &[Record],
    p: &RuntimeProfile,
    envelope: usize,
    rev: Seq,
    entry: &Entry,
    limit: usize,
    overflow: Option<AttemptId>,
) -> bool {
    let Some(seq) = rev.0.checked_add(1) else {
        return false;
    };
    let Entry::Compaction {
        covered_through, ..
    } = entry
    else {
        return false;
    };
    let keep = records.partition_point(|r| r.seq <= *covered_through);
    let mut records = records[keep..].to_vec();
    records.push(Record {
        seq: Seq(seq),
        entry: entry.clone(),
    });
    let target = p.replay_source();
    ion_core::context::estimate_with_recent(
        &records,
        &target,
        p.context.keep_recent_turns,
        envelope,
    ) <= limit
        || overflow
            .and_then(|attempt| project_pruned(&records, attempt, &target, &p.context, envelope))
            .is_some_and(|(_, out)| out.estimated_bytes <= limit)
}

pub(super) fn recent_turns(records: &[Record], limit: u64) -> usize {
    if limit == 0 {
        return 0;
    }
    let settled = records
        .iter()
        .filter(|rec| matches!(rec.entry, Entry::TurnEnded { .. }))
        .count();
    let Some(end) = records
        .iter()
        .rposition(|rec| matches!(rec.entry, Entry::TurnEnded { .. }))
    else {
        return 0;
    };
    let mut n = 0;
    let mut bytes = 0u128;
    for rec in records[..=end].iter().rev() {
        match &rec.entry {
            Entry::TurnEnded { .. } => n += 1,
            Entry::TurnStarted { input, .. } => {
                bytes += message_bytes(input);
                if (bytes * 2).div_ceil(7) >= u128::from(limit) {
                    break;
                }
            }
            Entry::SteerAdmitted { input, .. } | Entry::AssistantCommitted { msg: input, .. } => {
                bytes += message_bytes(input)
            }
            Entry::ToolResult {
                model_view, images, ..
            } => {
                bytes += model_view.len() as u128;
                bytes += images
                    .iter()
                    .map(|img| img.data_b64.len() as u128)
                    .sum::<u128>();
            }
            _ => {}
        }
    }
    n.min(settled.saturating_sub(1))
}

fn message_bytes(msg: &Message) -> u128 {
    serde_json::to_vec(msg).map_or(0, |buf| buf.len() as u128)
}
