use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use ion_wire::{ContentPart, ImageData, Message, OpaqueSig, ProviderId, Role};
use serde::Serialize;

use crate::journal::tool_calls;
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
    let req = project(records, target_provider);
    let estimated_bytes = size(&req.messages).saturating_add(envelope);
    ProjectedContext {
        messages: req
            .messages
            .into_iter()
            .map(MessageView::into_owned)
            .collect(),
        pinned: req.pinned.to_vec(),
        microcompacted: req.microcompacted,
        needs_compaction: estimated_bytes
            > cfg.max_input_bytes.saturating_sub(cfg.reply_reserve_bytes),
        estimated_bytes,
    }
}

pub fn estimate_request_bytes(
    records: &[Record],
    target_provider: &ProviderId,
    envelope: usize,
) -> usize {
    size(&project(records, target_provider).messages).saturating_add(envelope)
}

#[derive(Default)]
struct Projection<'a> {
    messages: Vec<MessageView<'a>>,
    pinned: &'a [String],
    microcompacted: usize,
}

fn project<'a>(records: &'a [Record], target_provider: &ProviderId) -> Projection<'a> {
    let mut out = Projection::default();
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
        out.pinned = pinned;
        out.messages.push(MessageView {
            role: Role::System,
            parts: std::iter::once(summary)
                .chain(pinned)
                .map(|text| Part::View(View::Text(text)))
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
    let mut steers: Vec<(Seq, &Message)> = Vec::new();
    for rec in records.iter().filter(|rec| rec.seq > covered) {
        match &rec.entry {
            Entry::TurnStarted { input, .. } => {
                out.messages.extend(
                    steers
                        .drain(..)
                        .map(|(_, input)| MessageView::borrow(input)),
                );
                out.messages.push(MessageView::borrow(input));
            }
            Entry::SteerAdmitted { input, .. } => steers.push((rec.seq, input)),
            Entry::AssistantCommitted {
                turn,
                input_rev,
                msg,
                ..
            } => {
                let n = steers.partition_point(|(seq, _)| seq <= input_rev);
                out.messages.extend(
                    steers
                        .drain(..n)
                        .map(|(_, input)| MessageView::borrow(input)),
                );
                out.messages.push(MessageView::rebase(msg, target_provider));
                // Results must stay adjacent to their calls even when steering lands mid-batch.
                for (occ, ..) in tool_calls(rec.seq, msg) {
                    if let Some(entry) = results.get(&occ) {
                        out.add_result(
                            entry,
                            rec.seq < boundary
                                && settled.contains(turn)
                                && latest != Some(rec.seq)
                                && signed.is_none_or(|seq| rec.seq > seq),
                        );
                    }
                }
                out.messages.extend(
                    steers
                        .drain(..)
                        .map(|(_, input)| MessageView::borrow(input)),
                );
            }
            _ => {}
        }
    }
    out.messages.extend(
        steers
            .into_iter()
            .map(|(_, input)| MessageView::borrow(input)),
    );
    out
}

impl<'a> Projection<'a> {
    fn add_result(&mut self, entry: &'a Entry, compact: bool) {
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
            let result = |text, images| View::ToolResult {
                call_id,
                name: tool,
                text,
                images,
                is_error: *status != ToolStatus::Ok,
            };
            let mut part = result(Cow::Borrowed(model_view.as_str()), images.as_slice());
            if compact {
                let text = artifact
                    .as_ref()
                    .map_or(Cow::Borrowed("[Tool output omitted]"), |artifact| {
                        Cow::Owned(stub(artifact))
                    });
                let stub = result(text, &[]);
                if size(&stub) < size(&part) {
                    part = stub;
                    self.microcompacted += 1;
                }
            }
            self.messages.push(MessageView {
                role: Role::Tool,
                parts: vec![Part::View(part)],
            });
        }
    }
}

#[derive(Serialize)]
struct MessageView<'a> {
    role: Role,
    parts: Vec<Part<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Part<'a> {
    Borrowed(&'a ContentPart),
    View(View<'a>),
}

#[derive(Serialize)]
enum View<'a> {
    Text(&'a str),
    Reasoning {
        text: &'a str,
        sig: Option<&'a OpaqueSig>,
    },
    ToolResult {
        call_id: &'a str,
        name: &'a str,
        text: Cow<'a, str>,
        images: &'a [ImageData],
        is_error: bool,
    },
}

impl<'a> MessageView<'a> {
    fn borrow(msg: &'a Message) -> Self {
        Self {
            role: msg.role,
            parts: msg.parts.iter().map(Part::Borrowed).collect(),
        }
    }

    fn rebase(msg: &'a Message, provider: &ProviderId) -> Self {
        let parts = msg.parts.iter().filter_map(|part| match part {
            ContentPart::Reasoning {
                text,
                sig: Some(sig),
            } if sig.provider != *provider => {
                (!text.is_empty()).then_some(Part::View(View::Reasoning { text, sig: None }))
            }
            _ => Some(Part::Borrowed(part)),
        });
        Self {
            role: msg.role,
            parts: parts.collect(),
        }
    }

    fn into_owned(self) -> Message {
        Message {
            role: self.role,
            parts: self
                .parts
                .into_iter()
                .map(|part| match part {
                    Part::Borrowed(part) => part.clone(),
                    Part::View(View::Text(text)) => ContentPart::Text(text.into()),
                    Part::View(View::Reasoning { text, sig }) => ContentPart::Reasoning {
                        text: text.into(),
                        sig: sig.cloned(),
                    },
                    Part::View(View::ToolResult {
                        call_id,
                        name,
                        text,
                        images,
                        is_error,
                    }) => ContentPart::ToolResult {
                        call_id: call_id.into(),
                        name: name.into(),
                        text: text.into_owned(),
                        images: images.to_vec(),
                        is_error,
                    },
                })
                .collect(),
        }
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
                pending.extend(tool_calls(rec.seq, msg).map(|(occ, ..)| occ))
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
