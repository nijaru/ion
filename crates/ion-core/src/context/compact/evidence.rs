//! Select evidence for a new checkpoint without changing replay of an old one.
use std::borrow::Cow;

use ion_wire::{ContentPart, Message};
use serde_json::json;

use super::{EXCERPT_BYTES, Record, ToolStatus, excerpt, project, size};
use crate::{
    OccurrenceId,
    context::{Destination, Part, View},
    journal::tool_calls,
    transcript::tool_target,
};

const MODEL_BYTES: usize = 2_000;

#[derive(Clone, Copy)]
pub(super) enum Output {
    // An active split is reconstructed on reopen. Changing its text can
    // invalidate the prefix against which a later reply was signed.
    Frozen,
    Checkpoint,
}

impl Output {
    pub(super) fn label<'a>(
        self,
        records: &[Record],
        occ: OccurrenceId,
        tool: &'a str,
    ) -> Cow<'a, str> {
        // A failed edit is not a modified file. Keep its target next to the
        // verdict instead, resolving by occurrence rather than reusable call ID.
        let tool = excerpt(tool);
        if let Self::Checkpoint = self
            && let Ok(i) = records.binary_search_by_key(&occ.seq, |r| r.seq)
            && let crate::Entry::AssistantCommitted { msg, .. } = &records[i].entry
            && let Some((_, _, name, args)) = tool_calls(occ.seq, msg).nth(usize::from(occ.idx))
            && let Some(target) = tool_target(name, args, None)
        {
            return format!("{tool} ({target})").into();
        }
        tool.into()
    }

    pub(super) fn render(self, text: &str) -> Cow<'_, str> {
        match self {
            Self::Frozen => excerpt(text).into(),
            Self::Checkpoint => preview(text.trim(), EXCERPT_BYTES),
        }
    }
}

// Keep the initial context and the final diagnostic. The marker counts
// against the allowance, including when a cut falls inside a UTF-8 scalar.
fn preview(text: &str, limit: usize) -> Cow<'_, str> {
    const GAP: &str = "\n[… omitted …]\n";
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
        Part::View(View::ToolCall { id, name, args }) => {
            let bytes = size(args);
            let args = if bytes <= MODEL_BYTES {
                args.clone()
            } else {
                json!({"omitted_argument_bytes": bytes, "target": tool_target(name, args, None)})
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
