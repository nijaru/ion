use super::{Effect, MachineError, PlanBuilder, Step, invalid, next, tools};
use crate::{
    ActiveTurnSummary, AttemptId, Entry, JournalHead, Seq, TurnOutcome, WallMs, journal::calls,
};
use ion_wire::{ContentPart, Message, Response, Role, StopReason};

pub(super) fn done(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    attempt: AttemptId,
    mut resp: Response,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    let turn = active.turn;
    let dispatch =
        !active.stopping && matches!(resp.stop, StopReason::ToolUse | StopReason::EndTurn);
    if active.stopping || resp.stop == StopReason::MaxTokens {
        resp.parts
            .retain(|part| matches!(part, ContentPart::Text(_)));
    } else if !dispatch {
        resp.parts
            .retain(|part| !matches!(part, ContentPart::ToolCall { .. }));
    }
    let msg = Message {
        role: Role::Assistant,
        parts: resp.parts,
    };
    let batch = if !dispatch {
        Vec::new()
    } else {
        let n = msg
            .parts
            .iter()
            .filter(|part| matches!(part, ContentPart::ToolCall { .. }))
            .count();
        if n > usize::from(u16::MAX) + 1 {
            return Err(invalid("tool batch exceeds occurrence capacity"));
        }
        let seq = Seq(head
            .rev
            .0
            .checked_add(1)
            .ok_or_else(|| invalid("sequence exhausted"))?);
        calls(seq, &msg)
            .map(|call| {
                let replay = active
                    .policy(&call.tool)
                    .ok_or_else(|| invalid("undeclared tool"))?;
                Ok((call, replay))
            })
            .collect::<Result<Vec<_>, MachineError>>()?
    };
    let mut step = PlanBuilder::new(head.rev, Vec::new());
    next(attempt)?;
    if !active.stopping || !msg.parts.is_empty() {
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
        let calls = batch
            .into_iter()
            .map(|(call, policy)| tools::dispatch(&mut step, turn, active.generation, call, policy))
            .collect();
        step.effects.push(Effect::RunTools { turn, calls });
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
    step.end(turn, outcome, wall_ms);
    Ok(step.build())
}
