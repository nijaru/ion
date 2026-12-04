use std::collections::BTreeSet;

use ion_wire::{ContentPart, Message, ProviderId};

use crate::{Entry, Record, Seq};

use super::{ContextConfig, latest_compaction, project, size, stub, tool_calls};

const SUMMARY_BYTES: usize = 4096;
const EXCERPT_BYTES: usize = 160;

/// Plans a settled-prefix compaction if the retained context and summary fit the input budget.
pub fn plan_compaction(
    records: &[Record],
    provider: &ProviderId,
    cfg: &ContextConfig,
    envelope_bytes: usize,
) -> Option<Entry> {
    let prev = previous(records);
    let covered = prev.map_or(Seq(0), |(seq, _, _)| seq);
    let after = records.partition_point(|rec| rec.seq <= covered);
    let records = &records[after..];
    let signed = records.iter().find_map(|rec| match &rec.entry {
        Entry::AssistantCommitted { msg, .. } if msg.parts.iter().any(|part| {
            matches!(part, ContentPart::Reasoning { sig: Some(sig), .. } if sig.provider == *provider)
        }) => Some(rec.seq),
        _ => None,
    });
    let cut = select_cut(records, cfg.keep_recent_turns, signed)?;
    let split = records.partition_point(|rec| rec.seq <= cut);
    let mut rec = Record {
        seq: Seq(records.last()?.seq.0.checked_add(1)?),
        entry: Entry::Compaction {
            covered_through: cut,
            summary: String::new(),
            pinned: prev.map_or_else(Vec::new, |(_, _, pinned)| pinned.to_vec()),
        },
    };
    let req = project(
        &records[split..],
        provider,
        cfg.keep_recent_turns,
        Some(&rec),
    );
    let budget = cfg
        .max_input_bytes
        .saturating_sub(cfg.reply_reserve_bytes)
        .checked_sub(envelope_bytes)?
        .checked_sub(size(&req.messages))?
        .min(SUMMARY_BYTES);
    let summary = summarize(
        &records[..split],
        prev.map(|(_, summary, _)| summary),
        budget,
    )?;
    if let Entry::Compaction { summary: text, .. } = &mut rec.entry {
        *text = summary;
    }
    Some(rec.entry)
}

pub fn select_compaction_cut(records: &[Record], keep_recent_turns: usize) -> Option<Seq> {
    let covered = previous(records).map_or(Seq(0), |(seq, _, _)| seq);
    let after = records.partition_point(|rec| rec.seq <= covered);
    select_cut(&records[after..], keep_recent_turns, None)
}

fn previous(records: &[Record]) -> Option<(Seq, &str, &[String])> {
    match &latest_compaction(records)?.entry {
        Entry::Compaction {
            covered_through,
            summary,
            pinned,
        } => Some((*covered_through, summary, pinned)),
        _ => None,
    }
}

fn select_cut(records: &[Record], keep_recent_turns: usize, signed: Option<Seq>) -> Option<Seq> {
    let mut ends = Vec::new();
    let mut active = None;
    let mut pending = BTreeSet::new();
    for rec in records {
        match &rec.entry {
            Entry::TurnStarted { turn, .. } => active = Some(*turn),
            Entry::AssistantCommitted { msg, .. } => {
                pending.extend(tool_calls(rec.seq, msg).map(|(occ, ..)| occ));
            }
            Entry::ToolIntent { occ, .. } => {
                pending.insert(*occ);
            }
            Entry::ToolResult { occ, .. } => {
                pending.remove(occ);
            }
            Entry::TurnEnded { turn, .. } if active == Some(*turn) => {
                let safe = pending.is_empty() && signed.is_none_or(|seq| rec.seq < seq);
                ends.push(safe.then_some(rec.seq));
                active = None;
            }
            _ => {}
        }
    }
    let n = ends.len().checked_sub(keep_recent_turns)?;
    ends[..n].iter().rev().find_map(|seq| *seq)
}

fn summarize(records: &[Record], prior: Option<&str>, mut room: usize) -> Option<String> {
    const HEADER: &str = "Earlier turns:";
    room = room.checked_sub(HEADER.len())?;
    let mut summary = String::from(HEADER);
    if let Some(prior) = prior {
        let prior = prior.strip_prefix(HEADER).unwrap_or(prior).trim();
        let limit = (room / 4).min(EXCERPT_BYTES);
        if !prior.is_empty() && limit >= 16 {
            let line = format!("\n{}", excerpt(prior));
            let (line, cost) = fit(&line, limit);
            summary.push_str(line);
            room -= cost;
        }
    }
    let mut lines = Vec::new();
    for rec in records.iter().rev() {
        let line = match &rec.entry {
            Entry::TurnStarted { input, .. } => note("User", input),
            Entry::SteerAdmitted { input, .. } => note("Steering", input),
            Entry::AssistantCommitted { msg, .. } => note("Assistant", msg),
            Entry::ToolResult {
                tool,
                status,
                model_view,
                artifact,
                ..
            } => {
                let tool = excerpt(tool);
                let text = excerpt(model_view);
                let span = artifact.as_ref().map(stub).unwrap_or_default();
                format!("\nTool {tool} ({status:?}) {span} {text}")
            }
            _ => continue,
        };
        let (text, cost) = fit(&line, room);
        if !text.is_empty() {
            room -= cost;
            lines.push(text.to_owned());
        }
        if room < 16 {
            break;
        }
    }
    for line in lines.into_iter().rev() {
        summary.push_str(&line);
    }
    Some(summary)
}

fn fit(text: &str, room: usize) -> (&str, usize) {
    let mut lo = 0;
    let mut hi = room.min(text.len());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let n = text.floor_char_boundary(mid);
        if size(&&text[..n]).saturating_sub(2) <= room {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let text = &text[..text.floor_char_boundary(lo)];
    (text, size(&text).saturating_sub(2))
}

fn note(label: &str, msg: &Message) -> String {
    let mut text = String::new();
    for part in &msg.parts {
        if let ContentPart::Text(part) = part {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(excerpt(part));
            if text.len() >= EXCERPT_BYTES {
                break;
            }
        }
    }
    if text.is_empty() {
        String::new()
    } else {
        format!("\n{label}: {}", excerpt(&text))
    }
}

fn excerpt(text: &str) -> &str {
    let text = text.trim();
    &text[..text.floor_char_boundary(EXCERPT_BYTES.min(text.len()))]
}
