use std::{borrow::Cow, collections::BTreeSet};

use ion_ai::{CheckpointProof, ContentPart, Message, NativeSummary, ReplaySource};

use crate::{AttemptId, CheckpointFiles, Entry, ExecutionNote, Record, Seq, ToolStatus};

pub(super) mod evidence;
mod files;
pub(super) mod split;
pub(super) use split::split;

use super::{ContextConfig, Destination, latest_compaction, project, size, stub, tool_calls};

const SUMMARY_BYTES: usize = 4096;
const INPUT_LIMIT: usize = 4;
const EXCERPT_BYTES: usize = 160;
const MIN_LINE: usize = 16;
const OMITTED: &str = "\n[instruction omitted]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPlan {
    pub covered_through: Seq,
    pub prior_summary: Option<String>,
    pub recent: Vec<ExecutionNote>,
    pub recent_inputs: Vec<String>,
    pub pinned: Vec<String>,
    pub messages_to_summarize: Vec<Message>,
    pub files: CheckpointFiles,
    pub custom_instructions: Option<String>,
}

/// Prepares a whole settled prefix. Set `keep_recent_turns` to zero for a forced cut.
pub fn prepare_compaction_prefix(
    records: &[Record],
    cfg: &ContextConfig,
    custom_instructions: Option<&str>,
) -> Option<CompactionPlan> {
    prepare_prefix(records, cfg, custom_instructions, None)
}

/// Project the settled conversation as seen by the provider, including a prior
/// checkpoint even when it was committed after the retained turns.
pub fn prepare_native_prefix(
    records: &[Record],
    cfg: &ContextConfig,
    target: &ReplaySource,
    replay_recent: usize,
) -> Option<CompactionPlan> {
    prepare_prefix(records, cfg, None, Some((target, replay_recent)))
}

fn prepare_prefix(
    records: &[Record],
    cfg: &ContextConfig,
    custom_instructions: Option<&str>,
    replay: Option<(&ReplaySource, usize)>,
) -> Option<CompactionPlan> {
    let covered_through = select_compaction_cut(records, cfg.keep_recent_turns)?;
    let prev = previous(records);
    let covered = prev.map_or(Seq(0), |(seq, _, _)| seq);
    let a = records.partition_point(|rec| rec.seq <= covered);
    let b = records.partition_point(|rec| rec.seq <= covered_through);
    // File paths are sent once in the structured fields, not as prior prose.
    let prior_summary = latest_compaction(records).and_then(|r| {
        let Entry::Compaction {
            summary, recent, ..
        } = &r.entry
        else {
            return None;
        };
        let mut text = summary.clone();
        evidence::append_inputs(&mut text, r.entry.supplemental_inputs());
        ExecutionNote::append(&mut text, recent);
        Some(text)
    });
    let messages_to_summarize = if let Some((source, recent)) = replay {
        project(
            &records[..b],
            Destination::Replay(source),
            recent,
            latest_compaction(records),
            None,
        )
        .messages
        .into_iter()
        .map(super::MessageView::into_owned)
        .collect()
    } else {
        evidence::messages(&records[a..b])
    };
    let files = files::collect(
        &records[a..b],
        latest_compaction(records),
        SUMMARY_BYTES / 2,
    );
    Some(CompactionPlan {
        covered_through,
        prior_summary,
        recent_inputs: if replay.is_none() {
            recent_inputs(&records[a..b], latest_compaction(records))
        } else {
            Vec::new()
        },
        recent: evidence::recent(&records[a..b], latest_compaction(records)),
        pinned: pins(&records[a..b], prev),
        messages_to_summarize,
        files,
        custom_instructions: custom_instructions.map(str::to_owned),
    })
}

/// Provider output for a prepared cut. The session owns the evidence and
/// decides whether the complete replacement fits, not the summarizer.
pub enum CompactionSummary {
    Text(String),
    Native(NativeSummary),
}

impl CompactionPlan {
    /// Finish the prepared cut against the current frozen input. Return only
    /// entries that fit together, including any split needed on overflow.
    /// A missing or oversized provider result falls back to local evidence.
    pub fn finish(
        self,
        records: &[Record],
        target: &ReplaySource,
        cfg: &ContextConfig,
        room: usize,
        overflow: Option<AttemptId>,
        summary: Option<CompactionSummary>,
    ) -> Option<Vec<Entry>> {
        let cut = self.covered_through;
        let local = |window| local_checkpoint(records, cut, target, cfg, room, overflow, window);
        summary
            .and_then(|summary| {
                let (summary, proof) = match summary {
                    CompactionSummary::Text(text) => (text, None),
                    CompactionSummary::Native(NativeSummary::Signed(s)) => {
                        (s.content, Some(Box::new(CheckpointProof::Signed(s.proof))))
                    }
                    CompactionSummary::Native(NativeSummary::Window(window)) => {
                        return local(Some(window));
                    }
                };
                let rec = Record {
                    seq: Seq(records.last()?.seq.0.checked_add(1)?),
                    entry: Entry::Compaction {
                        covered_through: cut,
                        summary,
                        recent: self.recent,
                        recent_inputs: self.recent_inputs,
                        files: self.files,
                        local_fallback: false,
                        proof,
                        pinned: self.pinned,
                    },
                };
                super::fit_checkpoint(records, rec, target, cfg, room, overflow)
            })
            .or_else(|| local(None))
    }
}

/// Plan a local-only checkpoint without building a model transcript.
pub fn plan_compaction(
    records: &[Record],
    target: &ReplaySource,
    cfg: &ContextConfig,
    envelope_bytes: usize,
) -> Option<Entry> {
    let room = cfg
        .max_input_bytes
        .checked_sub(cfg.reply_reserve_bytes)?
        .checked_sub(envelope_bytes)?;
    let cut = select_compaction_cut(records, cfg.keep_recent_turns)?;
    local_checkpoint(records, cut, target, cfg, room, None, None)?.pop()
}

fn local_checkpoint(
    records: &[Record],
    cut: Seq,
    target: &ReplaySource,
    cfg: &ContextConfig,
    room: usize,
    overflow: Option<AttemptId>,
    window: Option<ion_ai::ResponsesWindow>,
) -> Option<Vec<Entry>> {
    // Native windows have no readable summary. Reserve the opaque payload
    // before sizing the portable evidence for the same settled cut.
    let room = room.checked_sub(window.as_ref().map_or(0, ion_ai::ResponsesWindow::bytes))?;
    let prev = previous(records);
    let covered = prev.map_or(Seq(0), |(seq, _, _)| seq);
    let checkpoint = latest_compaction(records);
    let after = records.partition_point(|rec| rec.seq <= covered);
    let records = &records[after..];
    let split = records.partition_point(|rec| rec.seq <= cut);
    let mut rec = Record {
        seq: Seq(records.last()?.seq.0.checked_add(1)?),
        entry: Entry::Compaction {
            covered_through: cut,
            summary: String::new(),
            recent: Vec::new(),
            recent_inputs: Vec::new(),
            files: CheckpointFiles::default(),
            local_fallback: window.is_none(),
            proof: window.map(|w| Box::new(CheckpointProof::Window(w))),
            pinned: pins(&records[..split], prev),
        },
    };
    let prefix = &records[..split];
    let tail = &records[split..];
    let prior = prev.map(|(_, summary, _)| summary);
    let build = |bytes| {
        let budget = room.checked_sub(bytes)?.min(SUMMARY_BYTES);
        let mut recent = evidence::recent(prefix, checkpoint);
        let (summary, files) = summarize(prefix, prior, budget, &mut recent, checkpoint)?;
        Some((summary, files, recent))
    };
    let req = project(
        tail,
        Destination::Replay(target),
        cfg.keep_recent_turns,
        Some(&rec),
        None,
    );
    let (summary, files, recent) = build(size(&req.messages)).or_else(|| {
        let (_, view) = super::pruned_view(tail, overflow?, target, cfg, Some(&rec))?;
        build(size(&view.messages))
    })?;
    if let Entry::Compaction {
        summary: text,
        recent: notes,
        recent_inputs: inputs,
        files: paths,
        ..
    } = &mut rec.entry
    {
        *text = summary;
        *notes = recent;
        *inputs = recent_inputs(prefix, checkpoint);
        *paths = files;
    }
    super::fit_checkpoint(records, rec, target, cfg, room, overflow)
}

pub fn select_compaction_cut(records: &[Record], keep_recent_turns: usize) -> Option<Seq> {
    select_cut(uncovered(records), keep_recent_turns)
}

pub(super) fn uncovered(records: &[Record]) -> &[Record] {
    let covered = previous(records).map_or(Seq(0), |(seq, _, _)| seq);
    &records[records.partition_point(|rec| rec.seq <= covered)..]
}

fn previous(records: &[Record]) -> Option<(Seq, &str, &[String])> {
    match &latest_compaction(records)?.entry {
        Entry::Compaction {
            covered_through,
            summary,
            pinned,
            ..
        } => Some((*covered_through, summary, pinned)),
        _ => None,
    }
}

fn private_operator(records: &[Record], seq: Seq) -> bool {
    records.binary_search_by_key(&seq, |rec| rec.seq).is_ok_and(|i| {
        matches!(&records[i].entry, Entry::OperatorStarted { call, .. } if !call.include_in_context)
    })
}

// A successful summary can omit an interruption just as easily as a local excerpt.
// Carry the journal's verdict independently, without pinning arguments or output.
fn pins(records: &[Record], prev: Option<(Seq, &str, &[String])>) -> Vec<String> {
    const MORE: &str = "Additional tools interrupted or outcomes unknown; check history and verify before retrying.";
    let mut pins = prev.map_or_else(Vec::new, |(_, _, pinned)| pinned.to_vec());
    // One durable warning covers every lost peer settlement, even when the
    // bounded tool verdict list was already full before this cut.
    if records
        .iter()
        .any(|rec| matches!(rec.entry, Entry::AgentInterrupted { .. }))
        && !pins.iter().any(|s| s == super::AGENT_INTERRUPTED)
    {
        pins.push(super::AGENT_INTERRUPTED.into());
    }
    let mut stopped_batches = BTreeSet::new();
    // Prioritize possible effects over siblings that never started.
    for (status, verdict) in [
        (
            ToolStatus::Unknown,
            "outcome unknown; verify before retrying",
        ),
        (
            ToolStatus::Interrupted,
            "interrupted; verify partial effects before retrying",
        ),
        (ToolStatus::Skipped, "skipped"),
    ] {
        for rec in records {
            if let Entry::AgentReport {
                session,
                status: actual,
                ..
            } = &rec.entry
                && *actual == status
            {
                if pins.len() >= 4 {
                    if !pins.iter().any(|s| s == MORE) {
                        pins.push(MORE.into());
                    }
                    return pins;
                }
                pins.push(format!("Agent {}: {verdict}.", session.short()));
                continue;
            }
            let Entry::ToolResult {
                occ,
                tool,
                call_id,
                status: actual,
                ..
            } = &rec.entry
            else {
                continue;
            };
            if *actual != status || private_operator(records, occ.seq) {
                continue;
            }
            if status != ToolStatus::Skipped {
                stopped_batches.insert(occ.seq);
            } else if !stopped_batches.contains(&occ.seq) {
                continue;
            }
            // Repeated stops must not grow the mandatory context indefinitely.
            if pins.len() >= 4 {
                if status != ToolStatus::Skipped && !pins.iter().any(|s| s == MORE) {
                    pins.push(MORE.into());
                }
                return pins;
            }
            let label = if tool.len() + call_id.len() <= 80
                && !tool.chars().chain(call_id.chars()).any(char::is_control)
            {
                format!("{tool} ({call_id})")
            } else {
                format!("Tool call {}:{}", occ.seq.0, occ.idx)
            };
            pins.push(format!("{label}: {verdict}."));
        }
    }
    pins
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

fn summarize(
    records: &[Record],
    prior: Option<&str>,
    mut room: usize,
    recent: &mut Vec<ExecutionNote>,
    checkpoint: Option<&Record>,
) -> Option<(String, CheckpointFiles)> {
    const HEADER: &str = "Earlier turns:";
    room = room.checked_sub(HEADER.len())?;
    let prior = prior
        .map(|s| s.strip_prefix(HEADER).unwrap_or(s).trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    // Give new observations room, but don't discard earlier context just because it was already summarized.
    let (_, reserved) = fit(prior, room / 4);
    let reserved = if prior.is_empty() {
        0
    } else {
        reserved
            .max((size(PRIOR_CUT) - 2).min(size(prior)))
            .min(room)
    };
    room -= reserved;
    let (chosen, mut room) = instructions(records, room)?;
    room -= evidence::fit_recent(recent, room);
    // File lists must never displace a complete instruction or an execution verdict.
    let files = files::collect(records, checkpoint, room.min(SUMMARY_BYTES / 2));
    room = room.checked_sub(size(&files.render()).saturating_sub(2))?;
    // Prior model-generated prose has separate quotes. Incorporate them
    // once into the local excerpt, without displacing verdicts.
    let count = records
        .iter()
        .filter(|r| instruction(&r.entry).is_some())
        .take(INPUT_LIMIT)
        .count();
    let mut inputs = prior_inputs(
        checkpoint.filter(|r| !r.entry.supplemental_inputs().is_empty()),
        count,
    );
    let mut rendered = String::new();
    while !inputs.is_empty() {
        rendered.clear();
        evidence::append_inputs(&mut rendered, inputs);
        if let Some(left) = room.checked_sub(size(&rendered) - 2) {
            room = left;
            break;
        }
        inputs = &inputs[1..];
    }
    let (lines, left) = observations(records, chosen, room, evidence::Output::Checkpoint(recent));
    let mut summary = String::from(HEADER);
    summary.push_str(&carried(prior, left + reserved)?);
    for line in lines {
        summary.push_str(&line);
    }
    evidence::append_inputs(&mut summary, inputs);
    Some((summary, files))
}

fn prior_inputs(previous: Option<&Record>, current: usize) -> &[String] {
    let Some(Entry::Compaction { recent_inputs, .. }) = previous.map(|r| &r.entry) else {
        return &[];
    };
    &recent_inputs[recent_inputs.len().saturating_sub(INPUT_LIMIT - current)..]
}

// The index evicts covered records. Carry only original input lines, never
// re-parse a summary (which can quote arbitrary tool output) as user input.
fn recent_inputs(records: &[Record], previous: Option<&Record>) -> Vec<String> {
    let mut room = 1024;
    let mut lines = Vec::new();
    for (seq, (role, input)) in records
        .iter()
        .rev()
        .filter_map(|r| Some((r.seq, instruction(&r.entry)?)))
        .take(INPUT_LIMIT)
    {
        // Inputs and execution notes have separate budgets. Use the same
        // journal positions so a correction can be dated against a check.
        let label = format!("#{} {role}", seq.0);
        let (line, cost) = if let Some(whole) = whole(&label, input, room) {
            whole
        } else {
            // Keep the notice attached if budget fitting later drops older inputs.
            let mut line = String::from(OMITTED);
            let mut cost = size(OMITTED) - 2;
            if cost > room {
                return lines.into_iter().rev().collect();
            }
            if let Some((suffix, extra)) = tail(&label, input, room - cost) {
                line.push_str(&suffix);
                cost += extra;
            }
            (line, cost)
        };
        room -= cost;
        lines.push(line);
    }
    for line in prior_inputs(previous, lines.len()).iter().rev() {
        let cost = size(line) - 2;
        if cost > room {
            break;
        }
        room -= cost;
        lines.push(line.clone());
    }
    lines.reverse();
    lines
}

// Reserve complete user instructions before observations; emit the selected lines in journal order.
fn instructions(records: &[Record], mut room: usize) -> Option<(Vec<(Seq, String)>, usize)> {
    // Reserve the omission notice before selecting partial instructions.
    // If every instruction fits, don't charge the notice against the budget.
    let mut available = room;
    let mut all_fit = true;
    for rec in records.iter().rev() {
        if let Some((label, input)) = instruction(&rec.entry) {
            match whole(label, input, available) {
                Some((_, cost)) => available -= cost,
                None => {
                    all_fit = false;
                    break;
                }
            }
        }
    }
    if !all_fit {
        room = room.checked_sub(size(OMITTED) - 2)?;
    }
    let mut chosen = Vec::new();
    let mut omitted = None;
    for rec in records.iter().rev() {
        let Some((label, input)) = instruction(&rec.entry) else {
            continue;
        };
        if let Some((line, cost)) = whole(label, input, room) {
            room -= cost;
            chosen.push((rec.seq, line));
            continue;
        }
        // An attached block can outgrow the room on its own. The words the user typed
        // still outrank every observation, so keep them whole and name the loss.
        if let Some((line, cost)) = tail(label, input, room) {
            room -= cost;
            chosen.push((rec.seq, line));
        }
        omitted.get_or_insert(rec.seq);
    }
    if let Some(seq) = omitted {
        chosen.push((seq, OMITTED.into()));
    }
    Some((chosen, room))
}

fn observations(
    records: &[Record],
    mut chosen: Vec<(Seq, String)>,
    mut room: usize,
    output: evidence::Output<'_>,
) -> (Vec<String>, usize) {
    for rec in records.iter().rev() {
        if room < MIN_LINE {
            break;
        }
        let line = match &rec.entry {
            Entry::TurnStarted {
                input,
                origin: crate::PromptOrigin::Continuation,
                ..
            } => note("Continuation", input),
            Entry::OperatorStarted { call, facts, .. } if call.include_in_context => {
                format!(
                    "\nOperator {}",
                    excerpt(&crate::ToolFacts::operator_label(call, facts.as_deref()))
                )
            }
            Entry::AssistantCommitted { msg, .. } => note("Assistant", msg),
            Entry::AgentInterrupted { .. } => format!("\n{}", super::AGENT_INTERRUPTED),
            Entry::AgentMessage { input, .. } | Entry::AgentReport { input, .. } => {
                note("Agent", input)
            }
            Entry::ToolResult {
                tool,
                status,
                model_view,
                artifact,
                occ,
                ..
            } => {
                if private_operator(records, occ.seq)
                    || matches!(output, evidence::Output::Checkpoint(notes) if notes.iter().any(|n| n.seq == rec.seq))
                {
                    continue;
                }
                // Reserve the status ahead of the name and text: a cut that clips an
                // `Unknown` status reads as a settled effect and invites a retry.
                let head = format!("\nTool ({status:?})");
                if size(&head).saturating_sub(2) > room {
                    continue;
                }
                let tool = output.label(records, *occ, tool);
                let text = output.render(model_view);
                let span = artifact.as_ref().map(stub).unwrap_or_default();
                format!("{head} {tool} {span} {text}")
            }
            _ => continue,
        };
        if line.is_empty() {
            continue;
        }
        let (text, cost) = fit(&line, room);
        if text.is_empty() {
            continue;
        }
        room -= cost;
        chosen.push((rec.seq, text.to_owned()));
    }
    chosen.sort_by_key(|(seq, _)| *seq);
    (chosen.into_iter().map(|(_, line)| line).collect(), room)
}

fn instruction(entry: &Entry) -> Option<(&'static str, &Message)> {
    match entry {
        Entry::TurnStarted {
            input,
            origin: crate::PromptOrigin::User(_),
            ..
        } => Some(("User", input)),
        Entry::SteerAdmitted { input, .. } => Some(("Steering", input)),
        _ => None,
    }
}

fn whole(label: &str, msg: &Message, room: usize) -> Option<(String, usize)> {
    let (text, omitted) = joined_text(msg);
    // Escaping can only increase the byte count. Don't format a large
    // paste just to reject it during each budget check.
    if text.len() > room {
        return None;
    }
    let note = nontext_note(omitted, &text);
    let line = format!("\n{label}: {text}{note}");
    let cost = size(&line) - 2;
    (cost <= room).then_some((line, cost))
}

/// An attached skill block ends at `</skill>`; everything after it is the user's own
/// request and stays whole when the block cannot. Without a skill block, trailing
/// paragraphs stay whole newest-first and omitted earlier paragraphs are named,
/// never silently dropped. Non-text parts are counted and named either way.
fn tail(label: &str, msg: &Message, room: usize) -> Option<(String, usize)> {
    let (text, omitted) = joined_text(msg);
    let note = nontext_note(omitted, &text);
    // Match the envelope emitted by skills::expand, not similar markup
    // or a closing tag mentioned in the middle of a sentence.
    let line = if text.starts_with("<skill name=\"") {
        let task = text.split_once("\n</skill>\n\n")?.1.trim();
        if task.is_empty() || task.len() > room {
            return None;
        }
        format!("\n{label}: {task}{note}")
    } else {
        trailing_line(label, &text, &note, room)?
    };
    let cost = size(&line) - 2;
    (cost <= room).then_some((line, cost))
}

fn trailing_line(label: &str, text: &str, note: &str, room: usize) -> Option<String> {
    let paras: Vec<&str> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let fixed = size(&format!("\n{label}: {note}")) - 2;
    let room = room.checked_sub(fixed)?;
    let mut bytes = 0usize;
    let mut best = None;
    for (from, para) in paras.iter().enumerate().rev() {
        // JSON-escaped lengths are additive; each pair of newlines costs four bytes.
        bytes = bytes
            .saturating_add(size(para) - 2)
            .saturating_add(if from + 1 < paras.len() { 4 } else { 0 });
        if bytes > room {
            break;
        }
        let marker = if from == 0 {
            0
        } else {
            size(&format!("[{from} earlier paragraph(s) omitted]\n\n")) - 2
        };
        if bytes.saturating_add(marker) <= room {
            best = Some(from);
        }
    }
    let from = best?;
    let cand = paras[from..].join("\n\n");
    Some(if from == 0 {
        format!("\n{label}: {cand}{note}")
    } else {
        format!("\n{label}: [{from} earlier paragraph(s) omitted]\n\n{cand}{note}")
    })
}

/// Joins the text parts of a message, counting non-text parts instead of
/// failing the whole instruction when one is present.
fn joined_text(msg: &Message) -> (Cow<'_, str>, usize) {
    if let [part] = msg.parts.as_slice()
        && let Some(text) = part.text()
    {
        return (Cow::Borrowed(text), 0);
    }
    let (mut out, mut omitted) = (String::new(), 0usize);
    for part in &msg.parts {
        match part.text() {
            Some(text) => {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(text);
            }
            None => omitted += 1,
        }
    }
    (Cow::Owned(out), omitted)
}

fn nontext_note(omitted: usize, text: &str) -> String {
    if omitted == 0 {
        String::new()
    } else if text.is_empty() {
        "[non-text input omitted]".into()
    } else {
        format!(" [{omitted} non-text part(s) omitted]")
    }
}

const PRIOR_CUT: &str = "\n[prior summary truncated]";

fn carried(prior: &str, room: usize) -> Option<String> {
    if prior.is_empty() {
        return Some(String::new());
    }
    let line = format!("\n{prior}");
    if size(&line) - 2 <= room {
        return Some(line);
    }
    // Even a line break can split a condition; never emit a partial line.
    let left = room.checked_sub(size(PRIOR_CUT) - 2)?;
    let (text, _) = fit(prior, left.saturating_sub(2));
    Some(text.rsplit_once('\n').map_or_else(
        || PRIOR_CUT.into(),
        |(head, _)| format!("\n{head}{PRIOR_CUT}"),
    ))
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
