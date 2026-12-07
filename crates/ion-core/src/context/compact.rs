use std::collections::BTreeSet;

use ion_wire::{ContentPart, Message, ProviderId};

use crate::{Entry, Record, Seq};

mod files;

use super::{ContextConfig, Part, View, latest_compaction, project, size, stub, tool_calls};

const SUMMARY_BYTES: usize = 4096;
const EXCERPT_BYTES: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPlan {
    pub covered_through: Seq,
    pub prior_summary: Option<String>,
    pub pinned: Vec<String>,
    pub messages_to_summarize: Vec<Message>,
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub custom_instructions: Option<String>,
}

impl CompactionPlan {
    pub fn append_file_lists(&self, summary: &mut String) {
        files::append(summary, &self.read_files, &self.modified_files);
    }
}

/// Prepares a whole settled prefix. Set `keep_recent_turns` to zero for a forced cut.
pub fn prepare_compaction_prefix(
    records: &[Record],
    provider: &ProviderId,
    cfg: &ContextConfig,
    custom_instructions: Option<&str>,
) -> Option<CompactionPlan> {
    let covered_through = select_compaction_cut(records, cfg.keep_recent_turns)?;
    let prev = previous(records);
    let covered = prev.map_or(Seq(0), |(seq, _, _)| seq);
    let a = records.partition_point(|rec| rec.seq <= covered);
    let b = records.partition_point(|rec| rec.seq <= covered_through);
    let prior_summary = prev.map(|(_, summary, _)| summary.to_owned());
    let messages_to_summarize: Vec<_> = project(&records[a..b], provider, 0, None, None)
        .messages
        .into_iter()
        .filter_map(|mut msg| {
            msg.parts.retain_mut(|part| match part {
                Part::Borrowed(ContentPart::Reasoning { .. } | ContentPart::Image(_))
                | Part::View(View::Reasoning { .. }) => false,
                Part::View(View::ToolResult { text, images, .. }) => {
                    *images = &[];
                    let n = text.floor_char_boundary(2000);
                    if n < text.len() {
                        *text = format!(
                            "{}\n[... {} more bytes truncated]",
                            &text[..n],
                            text.len() - n
                        )
                        .into();
                    }
                    true
                }
                _ => true,
            });
            (!msg.parts.is_empty()).then(|| msg.into_owned())
        })
        .collect();
    let (read_files, modified_files) = files::collect(&records[a..b], prior_summary.as_deref());
    Some(CompactionPlan {
        covered_through,
        prior_summary,
        pinned: prev.map_or_else(Vec::new, |(_, _, pinned)| pinned.to_vec()),
        messages_to_summarize,
        read_files,
        modified_files,
        custom_instructions: custom_instructions.map(str::to_owned),
    })
}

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
    let cut = select_cut(records, cfg.keep_recent_turns)?;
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
        None,
    );
    let budget = cfg
        .max_input_bytes
        .saturating_sub(cfg.reply_reserve_bytes)
        .checked_sub(envelope_bytes)?
        .checked_sub(size(&req.messages))?
        .min(SUMMARY_BYTES);
    let prefix = &records[..split];
    let prior = prev.map(|(_, summary, _)| summary);
    let (read, modified) = files::collect(prefix, prior);
    let mut lists = String::new();
    files::append(&mut lists, &read, &modified);
    let cost = size(&lists).saturating_sub(2);
    let summary = if cost <= budget / 2 {
        let mut summary = summarize(prefix, prior, budget - cost)?;
        files::append(&mut summary, &read, &modified);
        summary
    } else {
        summarize(prefix, prior, budget)?
    };
    if let Entry::Compaction { summary: text, .. } = &mut rec.entry {
        *text = summary;
    }
    Some(rec.entry)
}

pub fn select_compaction_cut(records: &[Record], keep_recent_turns: usize) -> Option<Seq> {
    let covered = previous(records).map_or(Seq(0), |(seq, _, _)| seq);
    let after = records.partition_point(|rec| rec.seq <= covered);
    select_cut(&records[after..], keep_recent_turns)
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

fn select_cut(records: &[Record], keep_recent_turns: usize) -> Option<Seq> {
    let mut ends = Vec::new();
    let mut active = None;
    let mut pending = BTreeSet::new();
    for rec in records {
        match &rec.entry {
            Entry::TurnStarted { turn, .. } => active = Some(*turn),
            Entry::OperatorStarted { turn, call, .. } if call.include_in_context => {
                active = Some(*turn)
            }
            Entry::AssistantCommitted { msg, .. } => {
                pending.extend(tool_calls(rec.seq, msg).map(|(occ, ..)| occ));
            }
            Entry::ToolIntent { occ, .. } => {
                pending.insert(*occ);
            }
            Entry::ToolResult { occ, .. } => {
                pending.remove(occ);
            }
            Entry::TurnEnded { turn, .. } => {
                if active == Some(*turn) {
                    ends.push(pending.is_empty().then_some(rec.seq));
                }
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
    let prior = prior
        .map(|s| s.strip_prefix(HEADER).unwrap_or(s).trim())
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| {
            format!("\n{}", &s[..s.floor_char_boundary(room)])
        });
    // Give new observations room, but don't discard earlier context just because it was already summarized.
    let (_, reserved) = fit(&prior, room / 4);
    room -= reserved;
    let mut lines = Vec::new();
    for rec in records.iter().rev() {
        let line = match &rec.entry {
            Entry::TurnStarted { input, origin, .. } => note(
                match origin {
                    crate::PromptOrigin::User => "User",
                    crate::PromptOrigin::Continuation => "Continuation",
                },
                input,
            ),
            Entry::OperatorStarted { call, .. } if call.include_in_context => {
                format!(
                    "\nOperator {}",
                    excerpt(&crate::transcript::operator_label(call))
                )
            }
            Entry::SteerAdmitted { input, .. } => note("Steering", input),
            Entry::AssistantCommitted { msg, .. } => note("Assistant", msg),
            Entry::ToolResult {
                tool,
                status,
                model_view,
                artifact,
                occ,
                ..
            } => {
                if let Ok(i) = records.binary_search_by_key(&occ.seq, |rec| rec.seq)
                    && matches!(&records[i].entry, Entry::OperatorStarted { call, .. } if !call.include_in_context)
                {
                    continue;
                }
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
    summary.push_str(fit(&prior, room + reserved).0);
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
        if let Some(part) = part.text() {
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

pub(super) fn excerpt(text: &str) -> &str {
    let text = text.trim();
    &text[..text.floor_char_boundary(EXCERPT_BYTES.min(text.len()))]
}
