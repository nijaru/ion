use std::sync::{Arc, Mutex};

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactRequest {
    pub instructions: Option<String>,
    pub continue_after_compaction: bool,
}

pub(crate) type CompactSlot = Arc<Mutex<Option<CompactRequest>>>;

#[derive(Default)]
pub struct CompactTool;

impl Tool for CompactTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "compact".into(),
            description: "Schedule context compaction when older context is no longer useful, preferably after completing a task or phase. Avoid compacting mid-investigation or before the current step is verified. Context-usage notes, if present, are informational. Finish the current step before calling this tool directly (not from code), then end this turn. If work remains, preserve its next action and blockers in the summary.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "instructions": {
                        "type": ["string", "null"],
                        "description": "What to preserve in the summary, including constraints, changed files, decisions, blockers, and next action."
                    },
                    "continue_after_compaction": {
                        "type": "boolean",
                        "description": "True resumes the active task from its next unfinished step; false finishes without a follow-up turn."
                    }
                },
                "required": ["continue_after_compaction"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let req: CompactRequest = serde_json::from_value(args)
                .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let slot = ctx.compact.ok_or_else(|| {
                ToolError::Failed("Compaction is unavailable or already pending.".into())
            })?;
            let mut slot = slot.lock().unwrap_or_else(|err| err.into_inner());
            if slot.is_some() {
                return Err(ToolError::Failed("Compaction is already pending.".into()));
            }
            let text = if req.continue_after_compaction {
                "Compaction scheduled. Unfinished work will resume after the summary is saved."
            } else {
                "Compaction scheduled. No follow-up turn will be started."
            };
            *slot = Some(req);
            Ok(ToolOutput {
                model_view: text.into(),
                ..ToolOutput::default()
            })
        })
    }
}
