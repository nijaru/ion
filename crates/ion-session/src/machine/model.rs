use std::collections::BTreeMap;

use super::{Effect, MachineError, Proposal, RejectedCall, Step, invalid, next, tools};
use crate::{
    ActiveTurnSummary, AttemptId, Entry, JournalHead, Seq, ToolStatus, TurnOutcome, WallMs,
    journal::calls, validate_tool_batch,
};
use ion_ai::{ContentPart, Message, Response, Role, StopReason};

impl super::TurnMachine {
    /// Check a fresh response before runtime hooks and again before planning.
    /// None means the response cannot dispatch tools. Historical commits use
    /// only structural batch validation, not today's admission policy.
    pub fn tool_batch(resp: &Response, stopping: bool) -> Result<Option<usize>, &'static str> {
        if stopping || !matches!(resp.stop, StopReason::ToolUse | StopReason::EndTurn) {
            return Ok(None);
        }
        let count = validate_tool_batch(&resp.parts)?;
        if count != 0 {
            for part in &resp.parts {
                match part {
                    ContentPart::ResponsesText { refusal: true, .. } => {
                        return Err("model response mixed a refusal with tool calls");
                    }
                    ContentPart::ToolCall { id, name, .. } if id.is_empty() || name.is_empty() => {
                        return Err("empty tool call ID or name");
                    }
                    _ => {}
                }
            }
        }
        Ok(Some(count))
    }
}

pub(super) fn done(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    attempt: AttemptId,
    mut resp: Response,
    rejected: Vec<RejectedCall>,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    let turn = active.turn;
    let batch_size = super::TurnMachine::tool_batch(&resp, active.stopping).map_err(invalid)?;
    if active.agent_prompt.is_some() {
        // A settled peer reply, including an empty cancellation, acknowledges
        // the prompt. Only a lost settlement can emit AgentInterrupted.
        resp.parts
            .retain(|part| part.text().is_some() || matches!(part, ContentPart::Reasoning { .. }));
    } else if active.stopping || resp.stop == StopReason::MaxTokens {
        resp.parts.retain(|part| part.text().is_some());
    } else if batch_size.is_none() {
        resp.parts
            .retain(|part| !matches!(part, ContentPart::ToolCall { .. }));
    }
    let msg = Message {
        role: Role::Assistant,
        parts: resp.parts,
    };
    let mut rejected_by_idx = BTreeMap::new();
    let batch = if let Some(n) = batch_size {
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
    } else {
        Vec::new()
    };
    let mut step = Proposal::new(head, Vec::new());
    next(attempt)?;
    if active.agent_prompt.is_some()
        || !msg.parts.is_empty()
        || (!active.stopping && resp.stop != StopReason::MaxTokens)
    {
        step.push(Entry::AssistantCommitted {
            turn,
            attempt,
            input_rev: active.last_attempt_input_rev,
            facts: Vec::new(),
            msg,
            stop: resp.stop.clone(),
            usage: resp.usage,
            response_id: resp.response_id,
        });
    } else {
        step.push(Entry::ModelAborted { turn, attempt });
    }
    if active.stopping {
        step.finish(active, TurnOutcome::Stopped, wall_ms);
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
                    evidence: Default::default(),
                    model_view: reason,
                    artifact: None,
                    images: Vec::new(),
                    compact: None,
                    scratch: None,
                }),
            }
        }
        if calls.is_empty() {
            step.model(turn, next(attempt)?);
        } else {
            step.effect = Some(Effect::RunTools {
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
        && active.delegations.is_empty()
        && let Some(crate::journal::Scheduled::AfterTurn(instructions)) = &active.compact
    {
        step.effect = Some(Effect::Compact {
            instructions: instructions.clone(),
            continuation: None,
        });
    }
    step.finish(active, outcome, wall_ms);
    Ok(step.build())
}
