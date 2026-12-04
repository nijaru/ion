use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use ion_wire::{ContentPart, Message, ProviderId, Role};

use crate::journal::calls;
use crate::{ArtifactRef, Entry, Record, Seq, ToolStatus, TurnId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextConfig {
    pub max_input_bytes: usize,
    pub reply_reserve_bytes: usize,
    pub keep_recent_turns: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProjectedContext {
    pub messages: Vec<Message>,
    pub pinned: Vec<String>,
    pub microcompacted: usize,
    pub needs_compaction: bool,
    pub estimated_bytes: usize,
}

pub fn batch_allowance(remaining_bytes: usize, slots: usize, per_item_cap: usize) -> usize {
    remaining_bytes
        .checked_div(slots)
        .map_or(0, |share| share.min(per_item_cap))
}

pub fn project_messages(
    records: &[Record],
    target_provider: &ProviderId,
    cfg: &ContextConfig,
) -> ProjectedContext {
    project_with_envelope(records, target_provider, cfg, 0)
}

pub fn project_with_envelope(
    records: &[Record],
    target_provider: &ProviderId,
    cfg: &ContextConfig,
    envelope: usize,
) -> ProjectedContext {
    let mut out = ProjectedContext::default();
    let mut covered = Seq(0);
    let mut boundary = Seq(0);
    if let Some(Record {
        seq,
        entry:
            Entry::Compaction {
                covered_through,
                summary,
                pinned,
            },
    }) = records
        .iter()
        .rev()
        .find(|rec| matches!(rec.entry, Entry::Compaction { .. }))
    {
        covered = *covered_through;
        boundary = *seq;
        out.pinned.clone_from(pinned);
        out.messages.push(Message {
            role: Role::System,
            parts: std::iter::once(summary)
                .chain(pinned)
                .cloned()
                .map(ContentPart::Text)
                .collect(),
        });
    }

    let mut results = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for rec in records.iter().filter(|rec| rec.seq > covered) {
        match &rec.entry {
            Entry::ToolResult { occ, .. } => {
                results.insert(*occ, &rec.entry);
            }
            Entry::TurnEnded { turn, .. } if rec.seq < boundary => {
                settled.insert(*turn);
            }
            _ => {}
        }
    }
    let latest = records.iter().rev().find_map(|rec| match &rec.entry {
        Entry::AssistantCommitted { msg, .. }
            if rec.seq > covered
                && rec.seq < boundary
                && msg
                    .parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::ToolCall { .. })) =>
        {
            Some(rec.seq)
        }
        _ => None,
    });

    // Freeze replacements at the compaction record so later requests reuse the same prefix.
    let signed = records.iter().rev().find_map(|rec| {
        if rec.seq <= covered || rec.seq >= boundary {
            return None;
        }
        match &rec.entry {
            Entry::AssistantCommitted { msg, .. }
                if msg.parts.iter().any(|part| matches!(part,
                    ContentPart::Reasoning { sig: Some(sig), .. } if sig.provider == *target_provider
                )) => Some(rec.seq),
            _ => None,
        }
    });
    let mut old = Vec::new();
    let mut steers: Vec<(Seq, &Message)> = Vec::new();
    for rec in records.iter().filter(|rec| rec.seq > covered) {
        match &rec.entry {
            Entry::TurnStarted { input, .. } => {
                out.messages
                    .extend(steers.drain(..).map(|(_, input)| input.clone()));
                out.messages.push(input.clone());
            }
            Entry::SteerAdmitted { input, .. } => steers.push((rec.seq, input)),
            Entry::AssistantCommitted {
                turn,
                input_rev,
                msg,
                ..
            } => {
                let n = steers.partition_point(|(seq, _)| seq <= input_rev);
                out.messages
                    .extend(steers.drain(..n).map(|(_, input)| input.clone()));
                out.messages.push(rebase(msg.clone(), target_provider));
                // Results must stay adjacent to their calls even when steering lands mid-batch.
                for call in calls(rec.seq, msg) {
                    if let Some(entry) = results.get(&call.occ) {
                        add_result(
                            &mut out.messages,
                            &mut old,
                            entry,
                            rec.seq < boundary
                                && settled.contains(turn)
                                && latest != Some(rec.seq)
                                && signed.is_none_or(|seq| rec.seq > seq),
                        );
                    }
                }
                out.messages
                    .extend(steers.drain(..).map(|(_, input)| input.clone()));
            }
            _ => {}
        }
    }
    out.messages
        .extend(steers.into_iter().map(|(_, input)| input.clone()));

    let budget = cfg.max_input_bytes.saturating_sub(cfg.reply_reserve_bytes);
    let mut bytes = size(&out.messages).saturating_add(envelope);
    for (i, stub) in old {
        let msg = &mut out.messages[i];
        let before = size(msg);
        let after = size(&stub);
        if after < before {
            *msg = stub;
            bytes -= before - after;
            out.microcompacted += 1;
        }
    }
    out.estimated_bytes = bytes;
    out.needs_compaction = bytes > budget;
    out
}

fn rebase(mut msg: Message, provider: &ProviderId) -> Message {
    msg.parts.retain_mut(|part| {
        if let ContentPart::Reasoning { text, sig } = part
            && sig.as_ref().is_some_and(|sig| sig.provider != *provider)
        {
            *sig = None;
            return !text.is_empty();
        }
        true
    });
    msg
}

fn add_result(
    messages: &mut Vec<Message>,
    old: &mut Vec<(usize, Message)>,
    entry: &Entry,
    compact: bool,
) {
    if let Entry::ToolResult {
        call_id,
        tool,
        model_view,
        images,
        status,
        artifact,
        ..
    } = entry
    {
        let part = ContentPart::ToolResult {
            call_id: call_id.clone(),
            name: tool.clone(),
            text: model_view.clone(),
            images: images.clone(),
            is_error: *status != ToolStatus::Ok,
        };
        if compact {
            let text = artifact
                .as_ref()
                .map_or_else(|| "[Tool output omitted]".into(), stub);
            old.push((
                messages.len(),
                Message {
                    role: Role::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id: call_id.clone(),
                        name: tool.clone(),
                        text,
                        images: Vec::new(),
                        is_error: *status != ToolStatus::Ok,
                    }],
                },
            ));
        }
        messages.push(Message {
            role: Role::Tool,
            parts: vec![part],
        });
    }
}

fn stub(artifact: &ArtifactRef) -> String {
    let qualifier = if artifact.complete { "" } else { ", partial" };
    format!(
        "[Artifact {} ({} bytes{qualifier})]",
        artifact.id.0, artifact.bytes
    )
}

fn size(value: &impl serde::Serialize) -> usize {
    let mut n = ByteCounter(0);
    serde_json::to_writer(&mut n, value).map_or(usize::MAX, |()| n.0)
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn select_compaction_cut(records: &[Record], keep_recent_turns: usize) -> Option<Seq> {
    let covered = records
        .iter()
        .rev()
        .find_map(|rec| match rec.entry {
            Entry::Compaction {
                covered_through, ..
            } => Some(covered_through),
            _ => None,
        })
        .unwrap_or_default();
    let mut ends = Vec::new();
    let mut active: Option<TurnId> = None;
    let mut pending = BTreeSet::new();
    for rec in records.iter().filter(|rec| rec.seq > covered) {
        match &rec.entry {
            Entry::TurnStarted { turn, .. } => active = Some(*turn),
            Entry::AssistantCommitted { msg, .. } => {
                pending.extend(calls(rec.seq, msg).map(|call| call.occ))
            }
            Entry::ToolIntent { occ, .. } => {
                pending.insert(*occ);
            }
            Entry::ToolResult { occ, .. } => {
                pending.remove(occ);
            }
            Entry::TurnEnded { turn, .. } if active == Some(*turn) => {
                ends.push(pending.is_empty().then_some(rec.seq));
                active = None;
            }
            _ => {}
        }
    }
    ends.len()
        .checked_sub(keep_recent_turns)
        .and_then(|n| ends[..n].iter().rev().find_map(|seq| *seq))
}
