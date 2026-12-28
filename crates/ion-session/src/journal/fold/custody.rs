use crate::{
    ActiveTurnSummary, Entry, JournalError, OccurrenceId, Seq, ToolStatus,
    journal::{ChildIntent, PendingIntent, ReplayPolicy, Scheduled, transition},
};
use std::sync::Arc;

pub(super) fn apply(
    active: &mut ActiveTurnSummary,
    seq: Seq,
    context: Option<&ion_ai::ModelContext>,
    entry: &Entry,
) -> Result<(), JournalError> {
    match entry {
        Entry::ToolIntent {
            occ,
            call_id,
            tool,
            args,
            replay,
            generation,
            ..
        } => {
            let policy = active.direct_policy(context, tool);
            if active.stopping || *generation != active.generation || policy != Some(*replay) {
                return Err(transition("invalid tool dispatch custody"));
            }
            if let Some(call) = active.unstarted_calls.remove(occ) {
                if call.call_id != *call_id || call.tool != *tool || call.args != *args {
                    return Err(transition("tool intent does not match the assistant call"));
                }
            } else {
                let old = active.pending_intents.get(occ).filter(|p| {
                    p.generation < *generation
                        && p.replay == ReplayPolicy::Idempotent
                        && p.call_id == *call_id
                        && p.tool == *tool
                        && p.args == *args
                });
                if old.is_none() || active.nested_roots.contains(occ) {
                    return Err(transition(
                        "tool intent does not match queued or recoverable work",
                    ));
                }
                active.unrecovered -= 1;
            }
            active.pending_intents.insert(
                *occ,
                Arc::new(PendingIntent {
                    occ: *occ,
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    args: args.clone(),
                    replay: *replay,
                    generation: *generation,
                }),
            );
        }
        Entry::ToolResult {
            occ,
            call_id,
            tool,
            status,
            evidence,
            artifact,
            images,
            compact,
            ..
        } => {
            if !evidence.valid()
                || (!evidence.is_empty()
                    && (*status == ToolStatus::Skipped
                        || active
                            .pending_intents
                            .get(occ)
                            .is_none_or(|p| p.generation != active.generation)))
            {
                return Err(transition("invalid tool evidence"));
            }
            if active.children.values().any(|child| child.root == *occ) {
                return Err(transition("tool still owns pending child calls"));
            }
            if let Some(reply) = evidence.reply() {
                if *status != ToolStatus::Ok
                    || active.is_operator()
                    || compact.is_some()
                    || active
                        .pending_intents
                        .get(occ)
                        .is_none_or(|p| p.args != *reply)
                {
                    return Err(transition("invalid final tool reply"));
                }
                active.final_reply = true;
            }
            if *status == ToolStatus::Unknown {
                active.unknown_tools.push(*occ);
            }
            if let Some(req) = compact {
                let intent = active.pending_intents.get(occ);
                if active.prompt != Some(crate::PromptOrigin::User)
                    || active.compact.is_some()
                    || *status != ToolStatus::Ok
                    || tool != "compact"
                    || intent.is_none_or(|p| {
                        serde_json::from_value::<crate::CompactRequest>(p.args.clone())
                            .as_ref()
                            .ok()
                            != Some(req)
                    })
                {
                    return Err(transition("invalid compaction request"));
                }
                active.compact = Some(if active.steer_pending || !active.delegations.is_empty() {
                    Scheduled::AfterTurn(req.instructions.clone())
                } else {
                    Scheduled::AfterBatch(req.clone())
                });
            }
            active.nested_roots.remove(occ);
            let valid = if let Some(p) = active.pending_intents.remove(occ) {
                let current = p.generation == active.generation;
                if !current {
                    active.unrecovered -= 1;
                }
                p.call_id == *call_id
                    && p.tool == *tool
                    && (current || *status == ToolStatus::Unknown)
            } else if let Some(call) = active.unstarted_calls.remove(occ) {
                ((active.stopping && *status == ToolStatus::Skipped)
                    || (!active.stopping
                        && *status == ToolStatus::Error
                        && artifact.is_none()
                        && images.is_empty()))
                    && call.call_id == *call_id
                    && call.tool == *tool
            } else {
                false
            };
            if !valid {
                return Err(transition("tool result does not match dispatched work"));
            }
            if !active.is_operator()
                && active.batch_empty()
                && !active.stopping
                && (!active.final_reply || active.steer_pending)
                && active.after_batch().is_none()
            {
                // Only a completed batch creates a new keep boundary. Recovery
                // and model retries must not unlock another cut by themselves.
                active.context_pruned = false;
                active.start_attempt(seq);
            }
        }
        Entry::ChildToolIntent {
            generation,
            parent,
            tool,
            args,
            replay,
            ..
        } => {
            if active.stopping
                || *generation != active.generation
                || active.policy(tool) != Some(*replay)
                || ion_ai::validate_tool_args(args).is_err()
            {
                return Err(transition("invalid child tool dispatch custody"));
            }
            let root = if let Some(p) = active
                .children
                .get(parent)
                .filter(|p| p.generation == *generation)
            {
                p.root
            } else if active
                .pending_intents
                .get(parent)
                .is_some_and(|p| p.generation == *generation)
            {
                *parent
            } else {
                return Err(transition("child tool requires a live parent intent"));
            };
            active.nested_roots.insert(root);
            active.children.insert(
                OccurrenceId { seq, idx: 0 },
                ChildIntent {
                    tool: tool.clone(),
                    parent: *parent,
                    root,
                    generation: *generation,
                },
            );
        }
        Entry::ChildToolObserved {
            occ,
            status,
            evidence,
            ..
        } => {
            if active.children.values().any(|child| child.parent == *occ) {
                return Err(transition("child tool still owns pending calls"));
            }
            let child = active
                .children
                .remove(occ)
                .ok_or_else(|| transition("child observation requires a pending intent"))?;
            if !evidence.valid()
                || evidence.reply().is_some()
                || (!evidence.is_empty()
                    && (*status == ToolStatus::Skipped || child.generation != active.generation))
            {
                return Err(transition("invalid child evidence"));
            }
            if child.generation != active.generation {
                if *status != ToolStatus::Unknown {
                    return Err(transition(
                        "old child intent can only be resolved as unknown",
                    ));
                }
                active.unrecovered -= 1;
            }
        }
        _ => return Err(transition("unexpected tool custody record")),
    }
    Ok(())
}
