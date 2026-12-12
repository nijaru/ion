use std::collections::BTreeMap;

use super::{Effect, MachineError, PlanBuilder, RejectedCall, Step, invalid, next, tools};
use crate::{
    ActiveTurnSummary, AttemptId, Entry, JournalHead, Seq, ToolStatus, TurnOutcome, WallMs,
    journal::calls, validate_tool_batch,
};
use ion_wire::{ContentPart, Message, Response, Role, StopReason};

pub(super) fn done(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    attempt: AttemptId,
    mut resp: Response,
    rejected: Vec<RejectedCall>,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    let turn = active.turn;
    let dispatch =
        !active.stopping && matches!(resp.stop, StopReason::ToolUse | StopReason::EndTurn);
    if active.stopping || resp.stop == StopReason::MaxTokens {
        resp.parts.retain(|part| part.text().is_some());
    } else if !dispatch {
        resp.parts
            .retain(|part| !matches!(part, ContentPart::ToolCall { .. }));
    }
    let msg = Message {
        role: Role::Assistant,
        parts: resp.parts,
    };
    let mut rejected_by_idx = BTreeMap::new();
    let batch = if !dispatch {
        Vec::new()
    } else {
        let n = validate_tool_batch(&msg.parts).map_err(invalid)?;
        for call in rejected {
            if usize::from(call.idx) >= n || rejected_by_idx.insert(call.idx, call.reason).is_some()
            {
                return Err(invalid("invalid rejected call index"));
            }
        }
        let seq = Seq(head
            .rev
            .0
            .checked_add(1)
            .ok_or_else(|| invalid("sequence exhausted"))?);
        calls(seq, &msg)
            .map(|call| {
                let disposition = if let Some(reason) = rejected_by_idx.remove(&call.occ.idx) {
                    Err(reason)
                } else {
                    Ok(active
                        .direct_policy(head.model_context.as_deref(), &call.tool)
                        .ok_or_else(|| invalid("undeclared tool"))?)
                };
                Ok((call, disposition))
            })
            .collect::<Result<Vec<_>, MachineError>>()?
    };
    let mut step = PlanBuilder::new(head.rev, Vec::new());
    next(attempt)?;
    if !msg.parts.is_empty() || (!active.stopping && resp.stop != StopReason::MaxTokens) {
        step.push(Entry::AssistantCommitted {
            turn,
            attempt,
            input_rev: active.last_attempt_input_rev,
            msg,
            stop: resp.stop.clone(),
            usage: resp.usage,
            response_id: resp.response_id,
        });
    } else {
        step.push(Entry::ModelAborted { turn, attempt });
    }
    if active.stopping {
        step.end(turn, TurnOutcome::Stopped, wall_ms);
        return Ok(step.build());
    }

    if !batch.is_empty() {
        let mut calls = Vec::new();
        for (call, disposition) in batch {
            match disposition {
                Ok(policy) => calls.push(tools::dispatch(
                    &mut step,
                    turn,
                    active.generation,
                    call,
                    policy,
                )),
                Err(reason) => step.push(Entry::ToolResult {
                    turn,
                    occ: call.occ,
                    call_id: call.call_id,
                    tool: call.tool,
                    status: ToolStatus::Error,
                    model_view: reason,
                    artifact: None,
                    images: Vec::new(),
                    compact: None,
                }),
            }
        }
        if calls.is_empty() {
            step.model(turn, next(attempt)?);
        } else {
            step.effects.push(Effect::RunTools {
                turn,
                calls,
                operator: false,
            });
        }
        return Ok(step.build());
    }

    let outcome = match resp.stop {
        StopReason::MaxTokens => TurnOutcome::MaxTokens,
        StopReason::ContentFilter => TurnOutcome::Failed("model response filtered".into()),
        StopReason::ToolUse => TurnOutcome::Failed("model requested tools without a call".into()),
        StopReason::Other(reason) => TurnOutcome::Failed(reason),
        StopReason::EndTurn if active.steer_pending => {
            step.model(turn, next(attempt)?);
            return Ok(step.build());
        }
        StopReason::EndTurn => TurnOutcome::Completed,
    };
    if outcome == TurnOutcome::Completed
        && let Some(crate::journal::Scheduled::AfterTurn(instructions)) = &active.compact
    {
        step.effects.push(Effect::Compact {
            instructions: instructions.clone(),
            continuation: None,
        });
    }
    step.end(turn, outcome, wall_ms);
    Ok(step.build())
}
