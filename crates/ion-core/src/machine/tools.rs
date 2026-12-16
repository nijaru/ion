use super::{
    Authority, DispatchedCall, Effect, MachineError, PlanBuilder, RecoveryProof, Step, invalid,
    next,
};
use crate::{
    ActiveTurnSummary, Entry, JournalHead, OccurrenceId, OperatorCall, QueuedCall, ReplayPolicy,
    Seq, ToolStatus, TurnId, TurnOutcome, WallMs,
};

pub(super) fn operator(
    head: &JournalHead,
    call: OperatorCall,
    authority: Authority,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    if let Some(active) = &head.active {
        return Err(MachineError::TurnActive(active.turn));
    }
    if !authority.valid() || authority.tool(&call.tool).is_none() || !call.args.is_object() {
        return Err(invalid("operator call is outside the tool authority"));
    }
    let turn = head.next_turn;
    if turn.0 == u64::MAX {
        return Err(invalid("turn ID exhausted"));
    }
    let seq = crate::journal::next_seq(head.rev).map_err(|_| invalid("revision exhausted"))?;
    let queued = call.queued(seq);
    let mut step = PlanBuilder::new(
        head.rev,
        vec![
            Entry::OperatorStarted {
                turn,
                call,
                wall_ms,
            },
            Entry::TurnResumed {
                turn,
                authority,
                generation: 1,
                wall_ms,
            },
        ],
    );
    let call = dispatch(&mut step, turn, 1, queued, ReplayPolicy::Unsafe);
    step.receipt = Some(turn);
    step.effects.push(Effect::RunTools {
        turn,
        calls: vec![call],
        operator: true,
    });
    Ok(step.build())
}

pub(super) fn resume(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    proof: RecoveryProof,
    auth: Authority,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    proof.check(head)?;
    let turn = active.turn;
    let generation = active
        .generation
        .checked_add(1)
        .ok_or_else(|| invalid("generation exhausted"))?;
    if head.authority_hash != Some(auth.hash()) {
        return Err(MachineError::AuthorityMismatch);
    }
    let mut step = PlanBuilder::new(
        head.rev,
        vec![Entry::TurnResumed {
            turn,
            authority: auth,
            generation,
            wall_ms,
        }],
    );
    for occ in active.children.keys().rev() {
        step.push(Entry::ChildToolObserved {
            turn,
            occ: *occ,
            status: ToolStatus::Unknown,
            model_view: "Child tool outcome unknown after interruption.".into(),
            artifact: None,
        });
    }
    let mut calls = Vec::new();
    for p in active.pending_intents.values() {
        if active.stopping
            || p.replay == ReplayPolicy::Unsafe
            || active.nested_roots.contains(&p.occ)
        {
            step.push(result(
                turn,
                p.occ,
                &p.call_id,
                &p.tool,
                ToolStatus::Unknown,
            ));
        } else {
            let call = QueuedCall {
                occ: p.occ,
                call_id: p.call_id.clone(),
                tool: p.tool.clone(),
                args: p.args.clone(),
            };
            calls.push(DispatchedCall {
                retry: true,
                ..dispatch(&mut step, turn, generation, call, p.replay)
            });
        }
    }
    if active.stopping {
        skip(&mut step, active);
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    } else if active.is_operator() {
        step.end(turn, TurnOutcome::Completed, wall_ms);
    } else {
        calls.extend(dispatch_queued(&mut step, active, generation)?);
        if calls.is_empty()
            && let Some(req) = active.after_batch()
        {
            compact(&mut step, active, req, wall_ms)?;
        } else if calls.is_empty() {
            let attempt = match active.in_flight_attempt {
                Some(attempt) => next(attempt)?,
                None => active.next_attempt,
            };
            step.model(turn, attempt);
        } else {
            calls.sort_unstable_by_key(|call| call.occ);
            step.effects.push(Effect::RunTools {
                turn,
                calls,
                operator: false,
            });
        }
    }
    Ok(step.build())
}

pub(super) fn stop(rev: Seq, active: &ActiveTurnSummary, wall_ms: WallMs) -> Step {
    if active.stopping {
        return Step::default();
    }
    let turn = active.turn;
    let mut step = PlanBuilder::new(rev, vec![Entry::TurnStopRequested { turn, wall_ms }]);
    step.effects.push(Effect::CancelActive { turn });
    skip(&mut step, active);
    if active.pending_intents.is_empty() && active.in_flight_attempt.is_none() {
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    }
    step.build()
}

pub(super) fn after_observation(
    step: &mut PlanBuilder,
    active: &ActiveTurnSummary,
    request: Option<&crate::CompactRequest>,
    wall_ms: WallMs,
) -> Result<(), MachineError> {
    if active.pending_intents.len() != 1 {
        return Ok(());
    }
    let turn = active.turn;
    if active.stopping {
        skip(step, active);
        step.end(turn, TurnOutcome::Stopped, wall_ms);
    } else if active.is_operator() {
        step.end(turn, TurnOutcome::Completed, wall_ms);
    } else if active.unstarted_calls.is_empty() {
        if !active.steer_pending
            && let Some(req) = request.or_else(|| active.after_batch())
        {
            compact(step, active, req, wall_ms)?;
        } else {
            step.model(turn, active.next_attempt);
        }
    } else {
        let calls = dispatch_queued(step, active, active.generation)?;
        step.effects.push(Effect::RunTools {
            turn,
            calls,
            operator: false,
        });
    }
    Ok(())
}

fn compact(
    step: &mut PlanBuilder,
    active: &ActiveTurnSummary,
    req: &crate::CompactRequest,
    wall_ms: WallMs,
) -> Result<(), MachineError> {
    // A lossy summary must not be the only record the next model sees of
    // an uncertain effect. The final observation is still in this plan.
    let unknown = active.unseen_unknown
        || step.plan.entries.iter().any(|e| {
            matches!(
                e,
                Entry::ToolResult {
                    status: ToolStatus::Unknown,
                    ..
                }
            )
        });
    const WARNING: &str =
        "Tool outcome unknown at checkpoint. Verify the effects before retrying any work.";
    if unknown && !req.continue_after_compaction {
        step.end(active.turn, TurnOutcome::Failed(WARNING.into()), wall_ms);
        return Ok(());
    }
    step.end(active.turn, TurnOutcome::Completed, wall_ms);
    // The summary is an optimization. A crash while producing it must leave
    // the promised next turn recoverable, never a falsely idle journal.
    let continuation = if req.continue_after_compaction {
        let turn = TurnId(
            active
                .turn
                .0
                .checked_add(1)
                .ok_or_else(|| invalid("turn ID exhausted"))?,
        );
        let mut text = String::from(
            "Automatic continuation from Ion. Resume the active user request at its next concrete unfinished step. Carry out remaining authorized work and checks, or give the user the still-needed final response.",
        );
        if unknown {
            text.push(' ');
            text.push_str(WARNING);
        }
        let input = ion_wire::Message {
            role: ion_wire::Role::User,
            parts: vec![ion_wire::ContentPart::Text(text)],
        };
        step.start(
            turn,
            None,
            input,
            crate::PromptOrigin::Continuation,
            active
                .authority()
                .ok_or(MachineError::AuthorityMismatch)?
                .clone(),
            wall_ms,
        )?;
        Some(turn)
    } else {
        None
    };
    step.effects.push(Effect::Compact {
        instructions: req.instructions.clone(),
        continuation,
    });
    Ok(())
}

fn dispatch_queued(
    step: &mut PlanBuilder,
    active: &ActiveTurnSummary,
    generation: u64,
) -> Result<Vec<DispatchedCall>, MachineError> {
    active
        .unstarted_calls
        .values()
        .cloned()
        .map(|call| {
            let replay = active
                .policy(&call.tool)
                .ok_or_else(|| invalid("undeclared queued tool"))?;
            Ok(dispatch(step, active.turn, generation, call, replay))
        })
        .collect()
}

pub(super) fn dispatch(
    step: &mut PlanBuilder,
    turn: TurnId,
    generation: u64,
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
        generation,
        occ,
        call_id: call_id.clone(),
        tool: tool.clone(),
        args: args.clone(),
        replay,
    });
    DispatchedCall {
        generation,
        occ,
        call_id,
        tool,
        args,
        replay,
        retry: false,
    }
}

fn skip(step: &mut PlanBuilder, active: &ActiveTurnSummary) {
    for call in active.unstarted_calls.values() {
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
        _ => "Interrupted before a result was recorded. The tool may have partially run.",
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
        compact: None,
    }
}
