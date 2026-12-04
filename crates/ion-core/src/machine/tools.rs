use super::{Authority, DispatchedCall, Effect, MachineError, Step, next};
use crate::{
    ActiveTurnSummary, Entry, JournalHead, OccurrenceId, PendingIntent, QueuedCall, ReplayPolicy,
    Seq, ToolStatus, TurnId, TurnOutcome, WallMs,
};

pub(super) fn resume(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    auth: Authority,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    if head.authority_hash != Some(auth.hash()) {
        return Err(MachineError::AuthorityMismatch);
    }
    let turn = active.turn;
    let mut step = Step::new(
        head.rev,
        vec![Entry::TurnResumed {
            turn,
            authority_hash: auth.hash(),
            wall_ms,
        }],
    );
    let mut calls = Vec::new();
    for p in &active.pending_intents {
        if active.stopping || p.replay == ReplayPolicy::Unsafe {
            step.push(result(
                turn,
                p.occ,
                &p.call_id,
                &p.tool,
                ToolStatus::Unknown,
            ));
        } else {
            calls.push(replay(p));
        }
    }
    if active.stopping {
        skip(&mut step, active);
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    } else {
        calls.extend(
            active
                .unstarted_calls
                .iter()
                .cloned()
                .map(|call| dispatch(&mut step, turn, call, ReplayPolicy::Unsafe)),
        );
        if calls.is_empty() {
            let attempt = match active.in_flight_attempt {
                Some(attempt) => next(attempt)?,
                None => active.next_attempt,
            };
            step.model(turn, attempt);
        } else {
            calls.sort_unstable_by_key(|call| call.occ);
            step.effects.push(Effect::RunTools { turn, calls });
        }
    }
    Ok(step)
}

pub(super) fn stop(rev: Seq, active: &ActiveTurnSummary, wall_ms: WallMs) -> Step {
    if active.stopping {
        return Step::default();
    }
    let turn = active.turn;
    let mut step = Step::new(rev, vec![Entry::TurnStopRequested { turn, wall_ms }]);
    step.effects.push(Effect::CancelActive { turn });
    skip(&mut step, active);
    if active.pending_intents.is_empty() && active.in_flight_attempt.is_none() {
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    }
    step
}

pub(super) fn after_observation(step: &mut Step, active: &ActiveTurnSummary, wall_ms: WallMs) {
    if active.pending_intents.len() != 1 {
        return;
    }
    let turn = active.turn;
    if active.stopping {
        skip(step, active);
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    } else if active.unstarted_calls.is_empty() {
        step.model(turn, active.next_attempt);
    } else {
        let calls = active
            .unstarted_calls
            .iter()
            .cloned()
            .map(|call| dispatch(step, turn, call, ReplayPolicy::Unsafe))
            .collect();
        step.effects.push(Effect::RunTools { turn, calls });
    }
}

pub(super) fn dispatch(
    step: &mut Step,
    turn: TurnId,
    call: QueuedCall,
    replay: ReplayPolicy,
) -> DispatchedCall {
    let QueuedCall {
        occ,
        call_id,
        tool,
        args,
    } = call;
    step.push(Entry::ToolIntent {
        turn,
        occ,
        call_id: call_id.clone(),
        tool: tool.clone(),
        args: args.clone(),
        replay,
    });
    DispatchedCall {
        occ,
        call_id,
        tool,
        args,
        replay,
    }
}

fn replay(p: &PendingIntent) -> DispatchedCall {
    DispatchedCall {
        occ: p.occ,
        call_id: p.call_id.clone(),
        tool: p.tool.clone(),
        args: p.args.clone(),
        replay: p.replay,
    }
}

fn skip(step: &mut Step, active: &ActiveTurnSummary) {
    for call in &active.unstarted_calls {
        step.push(result(
            active.turn,
            call.occ,
            &call.call_id,
            &call.tool,
            ToolStatus::Skipped,
        ));
    }
}

fn result(turn: TurnId, occ: OccurrenceId, call_id: &str, tool: &str, status: ToolStatus) -> Entry {
    let msg = match status {
        ToolStatus::Skipped => "Tool skipped because the turn was stopped.",
        _ => "Tool outcome unknown after interruption.",
    };
    Entry::ToolResult {
        turn,
        occ,
        call_id: call_id.into(),
        tool: tool.into(),
        status,
        model_view: msg.into(),
        artifact: None,
        images: Vec::new(),
    }
}
