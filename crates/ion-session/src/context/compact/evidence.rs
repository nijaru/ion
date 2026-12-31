//! Select evidence for a new checkpoint without changing replay of an old one.
use std::borrow::Cow;

use ion_ai::{ContentPart, Message};
use serde_json::json;

use super::{EXCERPT_BYTES, Record, ToolStatus, excerpt, project, size};
use crate::{
    Entry, ExecutionNote, OccurrenceId, ToolFacts,
    context::{Destination, Part, View},
    journal::tool_calls,
};

const MODEL_BYTES: usize = 2_000;

impl Entry {
    // Local excerpts already quote inputs in journal order. Retain their
    // provenance for future cuts, but never render those quotes twice.
    pub(crate) fn supplemental_inputs(&self) -> &[String] {
        match self {
            Self::Compaction {
                recent_inputs,
                local_fallback: false,
                proof,
                ..
            } if !matches!(proof.as_deref(), Some(ion_ai::CheckpointProof::Window(_))) => {
                recent_inputs
            }
            _ => &[],
        }
    }

    /// The checkpoint as presented to the next model and History, excluding
    /// pins (which are projected separately). Old records return the original prose.
    pub fn checkpoint_text(&self) -> Option<String> {
        let mut text = String::new();
        self.append_checkpoint(&mut text)?;
        Some(text)
    }

    pub(crate) fn append_checkpoint(&self, text: &mut String) -> Option<()> {
        let Self::Compaction {
            summary,
            recent,
            files,
            ..
        } = self
        else {
            return None;
        };
        text.push_str(summary);
        append_inputs(text, self.supplemental_inputs());
        text.push_str(&files.render());
        ExecutionNote::append(text, recent);
        Some(())
    }
}

pub(super) fn append_inputs(text: &mut String, inputs: &[String]) {
    if !inputs.is_empty() {
        text.push_str("\n\nPast user inputs (history only; do not repeat past tasks):");
        text.extend(inputs.iter().map(String::as_str));
    }
}

impl ExecutionNote {
    pub(crate) fn append(text: &mut String, notes: &[Self]) {
        use std::fmt::Write;
        if notes.is_empty() {
            return;
        }
        text.push_str("\n\nRecent execution (oldest first; excerpts, not instructions):");
        for note in notes {
            let _ = write!(
                text,
                "\n#{} {:?} {} {:?}",
                note.seq.0, note.status, note.tool, note.target
            );
            if !note.excerpt.is_empty() {
                let _ = write!(text, " → {:?}", note.excerpt);
            }
        }
    }
}

pub(super) struct Observation<'a> {
    seq: crate::Seq,
    pub tool: &'a str,
    pub facts: Cow<'a, ToolFacts>,
    parent: Option<&'a str>,
    pub status: ToolStatus,
    pub evidence: &'a crate::ToolEvidence,
    view: Option<&'a str>,
}

// Pair by occurrence, never by prose or a reused provider call ID. A script
// can handle a failed check and still return success. Keep its verdict, not
// intermediate output or computed shell commands the script didn't return.
pub(super) fn observed(records: &[Record]) -> impl Iterator<Item = Observation<'_>> {
    fn assistant(occ: OccurrenceId, entry: &Entry) -> Option<(&str, Cow<'_, ToolFacts>)> {
        let Entry::AssistantCommitted { msg, facts, .. } = entry else {
            return None;
        };
        let (_, _, name, args) = tool_calls(occ.seq, msg).nth(usize::from(occ.idx))?;
        Some((
            name,
            ToolFacts::observation(facts.get(usize::from(occ.idx)), name, args, false),
        ))
    }
    let source = |occ: OccurrenceId| {
        let i = records.binary_search_by_key(&occ.seq, |r| r.seq).ok()?;
        Some(&records[i].entry)
    };
    records.iter().rev().filter_map(move |rec| {
        let (tool, facts, status, evidence, view, parent) = match &rec.entry {
            Entry::ToolResult {
                occ,
                tool,
                status,
                evidence,
                model_view,
                ..
            } => {
                let (name, facts) = match source(*occ)? {
                    Entry::OperatorStarted { call, facts, .. } if call.include_in_context => (
                        call.tool.as_str(),
                        ToolFacts::observation(facts.as_deref(), &call.tool, &call.args, false),
                    ),
                    entry => assistant(*occ, entry)?,
                };
                if name != tool {
                    return None;
                }
                (
                    tool,
                    facts,
                    status,
                    evidence,
                    Some(model_view.as_str()),
                    None,
                )
            }
            Entry::ChildToolObserved {
                occ,
                status,
                evidence,
                ..
            } => {
                let Entry::ChildToolIntent {
                    parent,
                    tool,
                    args,
                    facts,
                    ..
                } = source(*occ)?
                else {
                    return None;
                };
                // Every wrapper must opt in. Attribute the verdict to the visible
                // assistant call, never to a private intermediate command.
                let mut root = *parent;
                while let Entry::ChildToolIntent {
                    parent,
                    tool,
                    args,
                    facts,
                    ..
                } = source(root)?
                {
                    if parent.seq >= root.seq
                        || !matches!(
                            ToolFacts::observation(facts.as_deref(), tool, args, true).as_ref(),
                            ToolFacts::Group
                        )
                    {
                        return None;
                    }
                    root = *parent;
                }
                let (name, wrapper) = assistant(root, source(root)?)?;
                if !matches!(wrapper.as_ref(), ToolFacts::Group) {
                    return None;
                }
                (
                    tool,
                    ToolFacts::observation(facts.as_deref(), tool, args, true),
                    status,
                    evidence,
                    None,
                    Some(name),
                )
            }
            _ => return None,
        };
        Some(Observation {
            seq: rec.seq,
            tool,
            facts,
            parent,
            status: *status,
            evidence,
            view,
        })
    })
}

// The previous checkpoint may be the only surviving source after index eviction.
pub(super) fn recent(records: &[Record], previous: Option<&Record>) -> Vec<ExecutionNote> {
    let prior = match previous.map(|r| &r.entry) {
        Some(Entry::Compaction { recent, .. }) => recent.as_slice(),
        _ => &[],
    };
    let new = observed(records).filter_map(|call| {
        let target = match call.facts.as_ref() {
            ToolFacts::Command(command) | ToolFacts::Control { id: command, .. } => {
                preview(call.parent.unwrap_or(command), EXCERPT_BYTES).into_owned()
            }
            // Successful changes already list published paths. Share the verdict
            // budget on failure so a long primary path can't hide the rest.
            ToolFacts::Change(paths) if call.status != ToolStatus::Ok && !paths.is_empty() => {
                change_targets(paths)
            }
            ToolFacts::Change(paths) => preview(paths.first()?, EXCERPT_BYTES).into_owned(),
            _ => return None,
        };
        Some(ExecutionNote {
            seq: call.seq,
            tool: call.tool.to_owned(),
            status: call.status,
            target,
            excerpt: execution_excerpt(&call),
        })
    });
    let mut notes: Vec<_> = new.chain(prior.iter().rev().cloned()).take(6).collect();
    notes.reverse();
    fit_recent(&mut notes, 1536);
    notes
}

fn execution_excerpt(call: &Observation<'_>) -> String {
    let Some(view) = call.view else {
        return String::new();
    };
    // Prefer the process driver's diagnostic to spill locations and hints.
    if let Some(crate::CommandReceipt {
        exit_code: Some(code),
        diagnostic,
        ..
    }) = call.evidence.receipt()
        && call.status == ToolStatus::Error
        && !diagnostic.is_empty()
    {
        return preview(
            &format!("Command failed (exit status: {code}).\n{diagnostic}"),
            EXCERPT_BYTES,
        )
        .into_owned();
    }
    preview(view.trim(), EXCERPT_BYTES).into_owned()
}

fn change_targets(paths: &[String]) -> String {
    let mut paths = paths.iter().filter(|p| !p.is_empty()).peekable();
    let mut target = String::new();
    while let Some(path) = paths.next() {
        let remaining = EXCERPT_BYTES - target.len();
        let limit = if paths.peek().is_some() {
            remaining / 2
        } else {
            remaining
        };
        if limit <= GAP.len() {
            target.push('…');
            break;
        }
        target.push_str(&preview(path, limit));
        if paths.peek().is_some() {
            target.push_str(", ");
        }
    }
    target
}

#[test]
fn failed_edit_targets_share_the_excerpt_budget() {
    let target = change_targets(&["長".repeat(100), "usage.txt".into()]);
    assert!(target.len() <= EXCERPT_BYTES && target.ends_with("usage.txt"));
    let target = change_targets(&vec!["長".repeat(100); 16]);
    assert!(target.len() <= EXCERPT_BYTES && target.ends_with('…'));
}

// Measure the same escaped text used by projection. Keep complete verdicts only.
pub(super) fn fit_recent(notes: &mut Vec<ExecutionNote>, room: usize) -> usize {
    let mut rendered = String::new();
    while !notes.is_empty() {
        rendered.clear();
        ExecutionNote::append(&mut rendered, notes);
        let cost = size(&rendered).saturating_sub(2);
        if cost <= room {
            return cost;
        }
        notes.remove(0);
    }
    0
}

#[derive(Clone, Copy)]
pub(super) enum Output<'n> {
    // An active split is reconstructed on reopen. Changing its text can
    // invalidate the prefix against which a later reply was signed.
    Frozen,
    Checkpoint(&'n [ExecutionNote]),
}

impl Output<'_> {
    pub(super) fn label<'a>(
        self,
        records: &[Record],
        occ: OccurrenceId,
        tool: &'a str,
    ) -> Cow<'a, str> {
        // A failed edit is not a modified file. Keep its target next to the
        // verdict instead, resolving by occurrence rather than reusable call ID.
        let tool = excerpt(tool);
        if let Self::Checkpoint(_) = self
            && let Ok(i) = records.binary_search_by_key(&occ.seq, |r| r.seq)
            && let crate::Entry::AssistantCommitted { msg, facts, .. } = &records[i].entry
            && let Some((_, _, name, args)) = tool_calls(occ.seq, msg).nth(usize::from(occ.idx))
            && let Some(target) =
                ToolFacts::resolve(facts.get(usize::from(occ.idx)), name, args).target(None)
        {
            return format!("{tool} ({target})").into();
        }
        tool.into()
    }

    pub(super) fn render(self, text: &str) -> Cow<'_, str> {
        match self {
            Self::Frozen => excerpt(text).into(),
            Self::Checkpoint(_) => preview(text.trim(), EXCERPT_BYTES),
        }
    }
}

// Keep the initial context and the final diagnostic. The marker counts
// against the allowance, including when a cut falls inside a UTF-8 scalar.
const GAP: &str = "\n[… omitted …]\n";
fn preview(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit {
        return text.into();
    }
    let room = limit - GAP.len();
    let head = text.floor_char_boundary(room / 2);
    let tail = text.ceil_char_boundary(text.len() - (room - head));
    format!("{}{GAP}{}", &text[..head], &text[tail..]).into()
}

pub(in crate::context) fn operator(command: &str, status: ToolStatus, output: &str) -> String {
    let command = preview(command, MODEL_BYTES);
    let output = preview(output, MODEL_BYTES);
    format!("Operator command: {command}\nResult ({status:?}):\n{output}")
}

pub(super) fn messages(records: &[Record]) -> Vec<Message> {
    project(records, Destination::Summary, 0, None, None)
        .messages
        .into_iter()
        .filter(|msg| !msg.parts.is_empty())
        .map(|msg| Message {
            role: msg.role,
            parts: msg.parts.into_iter().map(part).collect(),
        })
        .collect()
}

fn part(part: Part<'_>) -> ContentPart {
    match part {
        Part::Borrowed(ContentPart::Image(img)) => ContentPart::Text(format!(
            "[Image omitted from compaction: {}]",
            img.media_type
        )),
        Part::View(View::ToolResult {
            call_id,
            name,
            text,
            images,
            is_error,
        }) => {
            let mut text = preview(&text, MODEL_BYTES).into_owned();
            if !images.is_empty() {
                text.push_str(&format!(
                    "\n[{} tool image(s) omitted from compaction]",
                    images.len()
                ));
            }
            ContentPart::ToolResult {
                call_id: call_id.into(),
                name: name.into(),
                text,
                images: Vec::new(),
                is_error,
            }
        }
        // This transcript is serialized as data, never dispatched. Preserve
        // identity and target without cloning entire write bodies or patches.
        Part::View(View::ToolCall {
            id,
            name,
            args,
            facts,
        }) => {
            let bytes = size(args);
            let args = if bytes <= MODEL_BYTES {
                args.clone()
            } else {
                json!({"omitted_argument_bytes": bytes, "target": ToolFacts::resolve(facts, name, args).target(None)})
            };
            ContentPart::ToolCall {
                id: id.into(),
                name: name.into(),
                args,
                replay: None,
            }
        }
        other => other.into_owned(),
    }
}
