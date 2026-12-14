mod compact;
mod usage;

pub use compact::{
    CompactionPlan, plan_compaction, prepare_compaction_prefix, select_compaction_cut,
};
pub use usage::{ContextUsage, bytes_for_tokens, estimate_context_tokens, recent_turns};

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use ion_wire::{ContentPart, ImageData, Message, ReplaySource, Role};
use serde::Serialize;

use crate::journal::tool_calls;
use crate::{ArtifactRef, AttemptId, Entry, Record, Seq, ToolStatus, TurnId};

#[derive(Clone, Copy)]
enum Prune {
    None,
    Settled,
    Active { pending: bool },
}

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
    target: &ReplaySource,
    cfg: &ContextConfig,
) -> ProjectedContext {
    project_with_envelope(records, target, cfg, 0)
}

pub fn project_with_envelope(
    records: &[Record],
    target: &ReplaySource,
    cfg: &ContextConfig,
    envelope: usize,
) -> ProjectedContext {
    let req = project(
        records,
        Some(target),
        cfg.keep_recent_turns,
        latest_compaction(records),
        None,
    );
    finish_projection(req, cfg, envelope)
}

/// Project and estimate the same request without building its view twice.
/// As in [`estimate_context_tokens`], only use measurements after `usage_since`.
pub fn project_with_usage(
    records: &[Record],
    target: &ReplaySource,
    cfg: &ContextConfig,
    envelope: usize,
    usage_since: Seq,
) -> (ProjectedContext, ContextUsage) {
    let req = project(
        records,
        Some(target),
        cfg.keep_recent_turns,
        latest_compaction(records),
        None,
    );
    let estimated_bytes = size(&req.messages).saturating_add(envelope);
    let usage = usage::estimate(&req, usage_since, || estimated_bytes);
    (finish_sized(req, cfg, estimated_bytes), usage)
}

/// Plans a durable cut without rewriting committed tool observations.
pub fn project_pruned(
    records: &[Record],
    attempt: AttemptId,
    target: &ReplaySource,
    cfg: &ContextConfig,
    envelope: usize,
) -> Option<(Entry, ProjectedContext)> {
    let active = records.iter().rev().find_map(|rec| match rec.entry {
        Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => Some(Some(turn)),
        Entry::TurnEnded { .. } => Some(None),
        _ => None,
    })??;
    let (keep_from, msg) = records.iter().rev().find_map(|rec| match &rec.entry {
        Entry::AssistantCommitted { turn, msg, .. } if *turn == active && has_calls(msg) => {
            Some((rec.seq, msg))
        }
        _ => None,
    })?;
    let mut pending: BTreeSet<_> = tool_calls(keep_from, msg).map(|(occ, ..)| occ).collect();
    for rec in records.iter().rev().take_while(|r| r.seq > keep_from) {
        if let Entry::ToolResult { occ, .. } = rec.entry {
            pending.remove(&occ);
        }
    }
    if !pending.is_empty() {
        return None;
    }
    let prev = records
        .iter()
        .filter_map(|rec| match rec.entry {
            Entry::ContextPruned {
                turn, keep_from, ..
            } if turn == active => Some(keep_from),
            _ => None,
        })
        .max();
    if let Some(prev) = prev
        && (keep_from <= prev || !compact::split::can_advance(records, prev))
    {
        return None;
    }
    let req = project(
        records,
        Some(target),
        cfg.keep_recent_turns,
        latest_compaction(records),
        Some((active, keep_from)),
    );
    req.pruned.then(|| {
        (
            Entry::ContextPruned {
                turn: active,
                attempt,
                keep_from,
                summarize: true,
            },
            finish_projection(req, cfg, envelope),
        )
    })
}

fn finish_projection(
    req: Projection<'_>,
    cfg: &ContextConfig,
    envelope: usize,
) -> ProjectedContext {
    let estimated_bytes = size(&req.messages).saturating_add(envelope);
    finish_sized(req, cfg, estimated_bytes)
}

fn finish_sized(
    req: Projection<'_>,
    cfg: &ContextConfig,
    estimated_bytes: usize,
) -> ProjectedContext {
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

/// Estimates request bytes when no recent settled turns are reserved from microcompaction.
pub fn estimate_request_bytes(records: &[Record], target: &ReplaySource, envelope: usize) -> usize {
    estimate_with_recent(records, target, 0, envelope)
}

/// Estimates the same context bytes as projection with the given recent-turn retention.
pub fn estimate_with_recent(
    records: &[Record],
    target: &ReplaySource,
    keep_recent_turns: usize,
    envelope: usize,
) -> usize {
    size(
        &project(
            records,
            Some(target),
            keep_recent_turns,
            latest_compaction(records),
            None,
        )
        .messages,
    )
    .saturating_add(envelope)
}

#[derive(Default)]
struct Projection<'a> {
    messages: Vec<MessageView<'a>>,
    pinned: &'a [String],
    microcompacted: usize,
    usage: Option<(Seq, usize, u64)>,
    pruned: bool,
}

fn latest_compaction(records: &[Record]) -> Option<&Record> {
    records
        .iter()
        .rev()
        .find(|rec| matches!(rec.entry, Entry::Compaction { .. }))
}

fn has_calls(msg: &Message) -> bool {
    msg.parts
        .iter()
        .any(|part| matches!(part, ContentPart::ToolCall { .. }))
}

fn project<'a>(
    records: &'a [Record],
    target: Option<&ReplaySource>,
    keep_recent_turns: usize,
    compaction: Option<&'a Record>,
    pending: Option<(TurnId, Seq)>,
) -> Projection<'a> {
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
    }) = compaction
    {
        covered = *covered_through;
        boundary = *seq;
        out.pinned = pinned;
        out.messages.push(MessageView {
            // Summaries can quote tool output; they are conversation history, not host instructions.
            role: Role::User,
            parts: std::iter::once(Part::View(View::Text(
                format!("Summary of earlier conversation:\n{summary}").into(),
            )))
            .chain(
                pinned
                    .iter()
                    .map(|text| Part::View(View::Text(text.into()))),
            )
            .collect(),
        });
    }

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
            Entry::AssistantCommitted { msg, .. } => {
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
                    if target.is_some_and(|t| {
                        msg.parts.iter().any(|part| {
                            matches!(part, ContentPart::Reasoning { sig: Some(_), .. } if t.accepts(part))
                        })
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
            } => {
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
    let mut splits: BTreeMap<_, _> = cuts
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
    let mut model = None;
    let mut source = None;
    let mut steers: Vec<(Seq, &Message)> = Vec::new();
    for rec in records.iter().filter(|rec| rec.seq > covered) {
        match &rec.entry {
            Entry::TurnStarted { input, .. } => {
                model = None;
                out.messages.extend(
                    steers
                        .drain(..)
                        .map(|(_, input)| MessageView::for_target(input, target)),
                );
                out.messages.push(MessageView::for_target(input, target));
            }
            Entry::OperatorStarted { call, .. } if call.include_in_context => {
                let occ = crate::OccurrenceId {
                    seq: rec.seq,
                    idx: 0,
                };
                if let Some(Entry::ToolResult {
                    model_view, status, ..
                }) = results.get(&occ)
                {
                    out.messages.extend(
                        steers
                            .drain(..)
                            .map(|(_, input)| MessageView::for_target(input, target)),
                    );
                    out.messages.push(MessageView {
                        role: Role::User,
                        parts: vec![Part::View(View::Text(
                            format!(
                                "Operator command: {}\nResult ({status:?}):\n{model_view}",
                                crate::transcript::operator_label(call),
                            )
                            .into(),
                        ))],
                    });
                }
            }
            Entry::TurnResumed { authority, .. } | Entry::AuthorityUpdated { authority, .. } => {
                model = Some(authority.model());
            }
            Entry::SteerAdmitted { input, .. } => steers.push((rec.seq, input)),
            Entry::ModelContext { change, .. } => {
                if let Some(ion_wire::ContextChange::Checkpoint(ctx)) = change.as_deref() {
                    source = Some(&ctx.source);
                }
                out.usage = None;
            }
            Entry::ContextPruned { .. } => out.usage = None,
            Entry::AssistantCommitted {
                turn,
                input_rev,
                msg,
                stop,
                usage,
                ..
            } => {
                let n = steers.partition_point(|(seq, _)| seq <= input_rev);
                out.messages.extend(
                    steers
                        .drain(..n)
                        .map(|(_, input)| MessageView::for_target(input, target)),
                );
                if let Some(summary) = splits.remove(&rec.seq) {
                    if let Some(summary) = summary {
                        out.messages.push(MessageView {
                            role: Role::User,
                            parts: vec![Part::View(View::Text(summary.into()))],
                        });
                    }
                    out.microcompacted += tool_calls(rec.seq, msg).count();
                    out.pruned |= pending.is_some_and(|(t, _)| t == *turn);
                    continue;
                }
                let view = MessageView::for_target(msg, target);
                if !view.parts.is_empty() || msg.parts.is_empty() {
                    out.messages.push(view);
                }
                if rec.seq > boundary
                    && target.is_some_and(|t| {
                        source.is_none_or(|s| s == t) && model.is_none_or(|m| m == &t.model)
                    })
                    && let Some(tokens) = usage::reported(stop, *usage)
                {
                    out.usage = Some((rec.seq, out.messages.len(), tokens));
                }
                let prune = if cuts
                    .get(turn)
                    .is_some_and(|(keep, signed, _)| rec.seq < *keep && rec.seq >= *signed)
                {
                    Prune::Active {
                        pending: pending.is_some_and(|(t, _)| t == *turn),
                    }
                } else if rec.seq < boundary
                    && settled.contains(turn)
                    && recent.is_none_or(|first| *turn < first)
                    && latest != Some(rec.seq)
                    && signed.is_none_or(|seq| rec.seq > seq)
                {
                    Prune::Settled
                } else {
                    Prune::None
                };
                // Results must stay adjacent to their calls even when steering lands mid-batch.
                for (occ, ..) in tool_calls(rec.seq, msg) {
                    if let Some(entry) = results.get(&occ) {
                        out.add_result(entry, prune);
                    }
                }
                out.messages.extend(
                    steers
                        .drain(..)
                        .map(|(_, input)| MessageView::for_target(input, target)),
                );
            }
            _ => {}
        }
    }
    out.messages.extend(
        steers
            .into_iter()
            .map(|(_, input)| MessageView::for_target(input, target)),
    );
    out
}

impl<'a> Projection<'a> {
    fn add_result(&mut self, entry: &'a Entry, prune: Prune) {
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
            let result = |text: Cow<'a, str>, images| View::ToolResult {
                call_id,
                name: tool,
                text: status.result_text(text),
                images,
                is_error: *status != ToolStatus::Ok,
            };
            let mut part = result(Cow::Borrowed(model_view.as_str()), images.as_slice());
            if !matches!(prune, Prune::None) {
                let mut note = artifact
                    .as_ref()
                    .map_or_else(|| "[Tool output omitted]".into(), stub);
                if matches!(prune, Prune::Active { .. }) {
                    let text = compact::excerpt(model_view);
                    if !text.is_empty() {
                        note.push('\n');
                        note.push_str(text);
                    }
                }
                let stub = result(Cow::Owned(note), &[]);
                if size(&stub) < size(&part) {
                    part = stub;
                    self.microcompacted += 1;
                    self.pruned |= matches!(prune, Prune::Active { pending: true });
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
    Text(Cow<'a, str>),
    ToolCall {
        id: &'a str,
        name: &'a str,
        args: &'a serde_json::Value,
    },
    ToolResult {
        call_id: &'a str,
        name: &'a str,
        text: Cow<'a, str>,
        images: &'a [ImageData],
        is_error: bool,
    },
}

/// Whether a committed assistant message earns a position in this replay.
pub fn projects_answer(msg: &Message, target: &ReplaySource) -> bool {
    msg.parts.is_empty() || MessageView::parts(msg, Some(target)).next().is_some()
}

impl<'a> MessageView<'a> {
    fn for_target(msg: &'a Message, target: Option<&ReplaySource>) -> Self {
        Self {
            role: msg.role,
            parts: Self::parts(msg, target).collect(),
        }
    }

    fn parts(msg: &'a Message, target: Option<&ReplaySource>) -> impl Iterator<Item = Part<'a>> {
        msg.parts.iter().filter_map(move |part| {
            let replay = msg.role == Role::Assistant && target.is_some_and(|t| t.accepts(part));
            Some(match part {
                ContentPart::Reasoning { .. } if !replay => return None,
                ContentPart::ResponsesText { text, .. } if !replay => {
                    Part::View(View::Text(text.into()))
                }
                ContentPart::ToolCall {
                    id,
                    name,
                    args,
                    replay: Some(_),
                } if !replay => Part::View(View::ToolCall { id, name, args }),
                _ => Part::Borrowed(part),
            })
        })
    }

    fn into_owned(self) -> Message {
        Message {
            role: self.role,
            parts: self
                .parts
                .into_iter()
                .map(|part| match part {
                    Part::Borrowed(part) => part.clone(),
                    Part::View(View::Text(text)) => ContentPart::Text(text.into_owned()),
                    Part::View(View::ToolCall { id, name, args }) => ContentPart::ToolCall {
                        id: id.into(),
                        name: name.into(),
                        args: args.clone(),
                        replay: None,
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

fn size(value: &(impl serde::Serialize + ?Sized)) -> usize {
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
