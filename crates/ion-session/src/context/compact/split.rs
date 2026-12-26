use super::{
    BTreeSet, ContentPart, EXCERPT_BYTES, Entry, Record, SUMMARY_BYTES, Seq, observations, size,
    tool_calls,
};
use crate::{ToolStatus, TurnId};

// ContextPruned freezes keep_from. Derive the same local checkpoint on reopen,
// without moving the journal's settled watermark past a live turn.
pub(crate) fn split(
    records: &[Record],
    turn: TurnId,
    keep: Seq,
    signed: Seq,
) -> Option<Vec<(Seq, Option<String>)>> {
    let end = records.partition_point(|r| r.seq < keep);
    let prefix = &records[..end];
    let start = prefix
        .iter()
        .rposition(|r| matches!(r.entry, Entry::TurnStarted { turn: t, .. } if t == turn))?;
    if prefix[start].seq <= signed {
        return None;
    }
    let (batch, bytes) = completed(&prefix[start + 1..])?;
    // For small call frames prefer the ordinary artifact/excerpt projection.
    if bytes <= 2 * EXCERPT_BYTES {
        return None;
    }
    // Steering takes effect at the first assistant input revision that includes it,
    // not necessarily the first assistant committed after admission.
    let mut steers = prefix[start..]
        .iter()
        .filter_map(|r| {
            matches!(
                r.entry,
                Entry::SteerAdmitted { .. }
                    | Entry::AgentMessage { .. }
                    | Entry::AgentReport { .. }
            )
            .then_some(r.seq)
        })
        .peekable();
    let mut spans = Vec::new();
    let mut calls = Vec::new();
    for (i, rec) in batch.iter().enumerate() {
        if let Entry::AssistantCommitted { input_rev, .. } = rec.entry {
            if i == 0 || steers.peek().is_some_and(|s| *s <= input_rev) {
                while steers.next_if(|s| *s <= input_rev).is_some() {}
                spans.push((i, calls.len()));
            }
            calls.push((rec.seq, None));
        }
    }
    let budget = SUMMARY_BYTES.min(bytes) / spans.len();
    let mut end = batch.len();
    for (i, first) in spans.into_iter().rev() {
        let mut summary = String::from("Earlier work this turn:");
        let room = budget.checked_sub(summary.len())?;
        let (lines, _) = observations(
            &batch[i..end],
            Vec::new(),
            room,
            super::evidence::Output::Frozen,
        );
        if lines.is_empty() {
            return None;
        }
        summary.extend(lines);
        calls[first].1 = Some(summary);
        end = i;
    }
    Some(calls)
}

pub(in crate::context) fn can_advance(records: &[Record], prev: Seq) -> bool {
    let start = records.partition_point(|r| r.seq < prev);
    completed(&records[start..]).is_some()
}

fn completed(prefix: &[Record]) -> Option<(&[Record], usize)> {
    let mut pending = BTreeSet::new();
    let mut first = None;
    let mut last = None;
    let mut bytes = 0usize;
    for (i, rec) in prefix.iter().enumerate() {
        match &rec.entry {
            Entry::AssistantCommitted { msg, .. } => {
                if !pending.is_empty()
                    || msg.parts.iter().any(|part| {
                        matches!(
                            part,
                            ContentPart::Reasoning { sig: Some(_), .. }
                                | ContentPart::ToolCall {
                                    replay: Some(_),
                                    ..
                                }
                                | ContentPart::ResponsesText {
                                    replay: Some(_),
                                    ..
                                }
                        )
                    })
                {
                    return None;
                }
                first.get_or_insert(i);
                pending.extend(tool_calls(rec.seq, msg).map(|(occ, ..)| occ));
                if pending.is_empty() {
                    return None;
                }
                bytes = bytes.saturating_add(size(msg));
            }
            Entry::ToolIntent { occ, .. } if !pending.contains(occ) => return None,
            Entry::ToolResult { occ, status, .. } => {
                if *status == ToolStatus::Unknown || !pending.remove(occ) {
                    return None;
                }
                if pending.is_empty() {
                    last = Some(i);
                }
            }
            Entry::TurnEnded { .. } => return None,
            _ => {}
        }
    }
    pending
        .is_empty()
        .then_some((&prefix[first?..=last?], bytes))
}
