use super::{
    Authority, DispatchedCall, Effect, ExecutionId, MachineError, Proposal, Step, invalid, next,
};
use crate::{
    ActiveTurnSummary, Entry, JournalHead, OccurrenceId, OperatorCall, QueuedCall, ReplayPolicy,
    ToolStatus, TurnId, TurnOutcome, WallMs,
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
    ion_ai::validate_tool_args(&call.args).map_err(invalid)?;
    if !authority.valid() || authority.tool(&call.tool).is_none() {
        return Err(invalid("operator call is outside the tool authority"));
    }
    let turn = head.next_turn;
    if turn.0 == u64::MAX {
        return Err(invalid("turn ID exhausted"));
    }
    let seq = crate::journal::next_seq(head.rev).map_err(|_| invalid("revision exhausted"))?;
    let queued = call.queued(seq);
    let mut step = Proposal::new(
        head,
        vec![
            Entry::OperatorStarted {
                facts: None,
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
    step.effect = Some(Effect::RunTools {
        turn,
        calls: vec![call],
        operator: true,
    });
    Ok(step.build())
}

pub(super) fn resume(
    head: &JournalHead,
    active: &ActiveTurnSummary,
    target: ExecutionId,
    auth: Authority,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    target.check(head)?;
    let turn = active.turn;
    let generation = active
        .generation
        .checked_add(1)
        .ok_or_else(|| invalid("generation exhausted"))?;
    if head.authority_hash != Some(auth.hash()) {
        return Err(MachineError::AuthorityMismatch);
    }
    let mut step = Proposal::new(head, Vec::new());
    // We cannot prove a dead host joined the child, even when the child's
    // final assistant output is present. Never replay a launch to fill the gap.
    for (run, source) in &active.delegations {
        step.report(turn, run, source, ToolStatus::Unknown,
            "Owner lost before settlement. Inspect effects and saved child history before retrying.", None);
    }
    step.push(Entry::TurnResumed {
        turn,
        authority: auth,
        generation,
        wall_ms,
    });
    if active.agent_prompt.is_some() {
        let attempt = active.in_flight_attempt.ok_or(MachineError::StaleAttempt)?;
        return Ok(step.interrupt_agent(active, attempt, None, wall_ms));
    }
    for occ in active.children.keys().rev() {
        step.push(Entry::ChildToolObserved {
            turn,
            occ: *occ,
            status: ToolStatus::Unknown,
            evidence: Default::default(),
            model_view: "Child tool outcome unknown after interruption.".into(),
            artifact: None,
        });
    }
    let mut retries = Vec::new();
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
            retries.push(DispatchedCall {
                retry: true,
                ..dispatch(&mut step, turn, generation, call, p.replay)
            });
        }
    }
    batch_exit(
        step,
        active,
        Batch::Recovered {
            generation,
            retries,
        },
        wall_ms,
    )
}

pub(super) fn stop(head: &JournalHead, active: &ActiveTurnSummary, wall_ms: WallMs) -> Step {
    if active.stopping {
        return Step::Noop;
    }
    let turn = active.turn;
    let mut step = Proposal::new(head, vec![Entry::TurnStopRequested { turn, wall_ms }]);
    step.effect = Some(Effect::CancelActive { turn });
    skip(&mut step, active);
    if active.pending_intents.is_empty() && active.in_flight_attempt.is_none() {
        step.finish(active, TurnOutcome::Stopped, wall_ms);
    }
    step.build()
}

pub(super) fn after_observation(
    step: Proposal,
    active: &ActiveTurnSummary,
    request: Option<&crate::CompactRequest>,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    batch_exit(step, active, Batch::Observed(request), wall_ms)
}

// The head predates this proposal. A live result covers one intent; recovery
// has already resolved every old intent and reported all lost delegations.
enum Batch<'a> {
    Observed(Option<&'a crate::CompactRequest>),
    Recovered {
        generation: u64,
        retries: Vec<DispatchedCall>,
    },
}

fn batch_exit(
    mut step: Proposal,
    active: &ActiveTurnSummary,
    batch: Batch<'_>,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    let turn = active.turn;
    if matches!(batch, Batch::Observed(_)) && active.pending_intents.len() != 1 {
        return Ok(step.build());
    }
    if let Some(outcome) = &active.joining {
        step.end(turn, outcome.clone(), wall_ms);
    } else if active.stopping {
        skip(&mut step, active);
        match batch {
            Batch::Observed(_) => step.finish(active, TurnOutcome::Stopped, wall_ms),
            Batch::Recovered { .. } => step.end(turn, TurnOutcome::Stopped, wall_ms),
        }
    } else if active.is_operator() {
        step.end(turn, TurnOutcome::Completed, wall_ms);
    } else {
        let recovered = matches!(batch, Batch::Recovered { .. });
        let (generation, mut calls, request) = match batch {
            Batch::Observed(request) => (active.generation, Vec::new(), request),
            Batch::Recovered {
                generation,
                retries,
            } => (generation, retries, None),
        };
        for call in active.unstarted_calls.values() {
            let replay = active
                .policy(&call.tool)
                .ok_or_else(|| invalid("undeclared queued tool"))?;
            calls.push(dispatch(&mut step, turn, generation, call.clone(), replay));
        }
        if !calls.is_empty() {
            calls.sort_unstable_by_key(|call| call.occ);
            step.effect = Some(Effect::RunTools {
                turn,
                calls,
                operator: false,
            });
        } else if let Some(outcome) = reply_outcome(active, &step) {
            if recovered {
                step.end(turn, outcome, wall_ms);
            } else {
                step.finish(active, outcome, wall_ms);
            }
        } else if !active.steer_pending
            && active.delegations.is_empty()
            && let Some(req) = request.or_else(|| active.after_batch())
        {
            compact(&mut step, active, req, wall_ms)?;
        } else {
            let attempt = match active.in_flight_attempt {
                Some(attempt) => next(attempt)?,
                None => active.next_attempt,
            };
            step.model(turn, attempt);
        }
    }
    Ok(step.build())
}

fn reply_outcome(active: &ActiveTurnSummary, step: &Proposal) -> Option<TurnOutcome> {
    // Recovered reports also queue input before the batch settles.
    if active.steer_pending
        || step
            .plan
            .entries
            .iter()
            .any(|e| matches!(e, Entry::AgentReport { .. }))
    {
        return None;
    }
    let replied = active.final_reply || step.plan.entries.iter().any(|entry| {
        matches!(entry, Entry::ToolResult { evidence, .. } if evidence.reply().is_some())
    });
    if !replied {
        return None;
    }
    // The reply proves the answer, not the effects of its siblings.
    let unknown = unknown_tools(active, step)
        .map(|occ| format!("{}:{}", occ.seq.0, occ.idx))
        .collect::<Vec<_>>();
    Some(if unknown.is_empty() {
        TurnOutcome::Completed
    } else {
        TurnOutcome::Failed(format!(
            "Unknown tool outcomes at occurrences {}; verify effects before retrying",
            unknown.join(", ")
        ))
    })
}

// The last observation (or several lost intents on recovery) is still in the plan.
fn unknown_tools<'a>(
    active: &'a ActiveTurnSummary,
    step: &'a Proposal,
) -> impl Iterator<Item = OccurrenceId> + 'a {
    active
        .unknown_tools
        .iter()
        .copied()
        .chain(step.plan.entries.iter().filter_map(|entry| match entry {
            Entry::ToolResult {
                status: ToolStatus::Unknown,
                occ,
                ..
            } => Some(*occ),
            _ => None,
        }))
}

fn compact(
    step: &mut Proposal,
    active: &ActiveTurnSummary,
    req: &crate::CompactRequest,
    wall_ms: WallMs,
) -> Result<(), MachineError> {
    // A lossy summary must not be the only record the next model sees of
    // an uncertain effect.
    let unknown = active.unknown_report || unknown_tools(active, step).next().is_some();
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
        let input = ion_ai::Message {
            role: ion_ai::Role::User,
            parts: vec![ion_ai::ContentPart::Text(text)],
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
        // SQLite can rebuild the current head from this turn alone.
        let questions: Vec<_> = active.mail.questions().cloned().collect();
        if !questions.is_empty() {
            step.push(Entry::OpenQuestions { turn, questions });
        }
        Some(turn)
    } else {
        None
    };
    step.effect = Some(Effect::Compact {
        instructions: req.instructions.clone(),
        continuation,
    });
    Ok(())
}

pub(super) fn dispatch(
    step: &mut Proposal,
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

fn skip(step: &mut Proposal, active: &ActiveTurnSummary) {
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
        evidence: Default::default(),
        model_view: msg.into(),
        artifact: None,
        images: Vec::new(),
        compact: None,
        scratch: None,
    }
}
