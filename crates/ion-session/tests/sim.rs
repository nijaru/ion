#![cfg(test)]

#[path = "sim/compaction.rs"]
mod compaction;
#[path = "sim/delegation.rs"]
mod delegation;
#[path = "sim/hardening.rs"]
mod hardening;
#[path = "sim/host.rs"]
mod host;
#[path = "sim/mail.rs"]
mod mail;
#[path = "sim/mem.rs"]
mod mem;
#[path = "sim/operator.rs"]
mod operator;
#[path = "sim/pending.rs"]
mod pending;
#[path = "sim/projection.rs"]
mod projection;
#[path = "sim/review.rs"]
mod review;
#[cfg(feature = "sqlite")]
#[path = "sim/sqlite.rs"]
mod sqlite;
#[path = "sim/tight_cut.rs"]
mod tight_cut;

use ion_ai::{
    ContentPart, Message, ModelId, ModelRef, OpaqueSig, ProviderId, ReplaySource, Response, Role,
    StopReason,
};
use ion_session::*;
use serde_json::json;

fn sid() -> SessionId {
    SessionId("simulation".into())
}

fn auth(name: &str) -> Authority {
    auth_with(name, [0; 32], ReplayPolicy::Unsafe)
}

fn auth_with(name: &str, schema_hash: [u8; 32], replay: ReplayPolicy) -> Authority {
    Authority::new(
        ModelRef {
            provider: ProviderId("provider".into()),
            model: ModelId(name.into()),
        },
        vec![ToolFingerprint {
            name: "tool".into(),
            schema_hash,
            implementation_hash: [0; 32],
            replay,
        }],
        [0; 32],
    )
}

fn msg(text: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(text.into())],
    }
}

fn submit(text: &str) -> Event {
    Event::Submit {
        key: Some(RequestKey("request".into())),
        input: msg(text),
        authority: auth("model"),
        wall_ms: WallMs(100),
    }
}

fn resume(model: &str) -> Event {
    Event::Resume {
        target: ExecutionId {
            session_id: sid(),
            turn: TurnId(1),
            generation: 1,
        },
        authority: auth(model),
        wall_ms: WallMs(90),
    }
}

fn plan(j: &impl Journal, ev: Event) -> Result<Step, MachineError> {
    let receipt = match &ev {
        Event::Submit { key: Some(key), .. } | Event::Steer { key: Some(key), .. } => {
            j.lookup_key(key).unwrap()
        }
        _ => None,
    };
    TurnMachine::step(&j.head().unwrap(), receipt.as_ref(), ev)
}

fn run(j: &mut impl Journal, ev: Event) -> AppliedStep {
    let step = plan(j, ev).unwrap();
    let Committed::Applied(applied) = step.commit(j).unwrap() else {
        panic!("expected a fresh commit");
    };
    applied
}

fn model(step: &AppliedStep) -> AttemptId {
    let Some(Effect::CallModel { attempt, .. }) = step.effect.as_ref() else {
        panic!("expected one model dispatch: {:?}", step.effect);
    };
    *attempt
}

fn calls(step: &AppliedStep) -> &[DispatchedCall] {
    let Some(Effect::RunTools { calls, .. }) = step.effect.as_ref() else {
        panic!("expected one tool dispatch: {:?}", step.effect);
    };
    calls
}

fn done(attempt: AttemptId, stop: StopReason, parts: Vec<ContentPart>) -> Event {
    done_for(TurnId(1), attempt, stop, parts)
}

fn done_for(turn: TurnId, attempt: AttemptId, stop: StopReason, parts: Vec<ContentPart>) -> Event {
    Event::ModelDone {
        turn,
        attempt,
        resp: Response {
            parts,
            stop,
            usage: None,
            response_id: None,
        },
        rejected: Vec::new(),
        wall_ms: WallMs(130),
    }
}

fn call() -> ContentPart {
    ContentPart::ToolCall {
        id: "provider may reuse this ID".into(),
        name: "tool".into(),
        args: json!({"arg": 1}),
        replay: None,
    }
}

fn route(provider: &str) -> ReplaySource {
    ReplaySource {
        scope: Some(ion_ai::ReplayScope::new("fixture", None)),
        model: ModelRef {
            provider: ProviderId(provider.into()),
            model: ModelId("model".into()),
        },
        api: Some(ion_ai::WireFormat::ChatCompletions),
    }
}
fn reasoning() -> ContentPart {
    ContentPart::Reasoning {
        text: "private analysis".into(),
        sig: Some(OpaqueSig {
            provider: ProviderId("provider".into()),
            payload: json!("signature"),
        }),
        source: Some(route("provider")),
    }
}

fn named_call(i: usize) -> ContentPart {
    let mut part = call();
    if i != 0
        && let ContentPart::ToolCall { id, .. } = &mut part
    {
        *id = format!("call-{i}");
    }
    part
}

fn batch(attempt: AttemptId, n: usize) -> Event {
    done(
        attempt,
        StopReason::ToolUse,
        (0..n).map(named_call).collect(),
    )
}

fn observe(call: &DispatchedCall, view: &str, artifact: Option<ArtifactRef>) -> Event {
    Event::ToolObserved {
        evidence: Default::default(),
        generation: call.generation,
        occ: call.occ,
        call_id: call.call_id.clone(),
        tool: call.tool.clone(),
        status: ToolStatus::Ok,
        model_view: view.into(),
        artifact,
        compact: None,
        scratch: None,
        images: Vec::new(),
        wall_ms: WallMs(120),
    }
}

fn finish(j: &mut impl Journal, attempt: AttemptId) {
    let turn = j.head().unwrap().active.unwrap().turn;
    let step = run(
        j,
        done_for(
            turn,
            attempt,
            StopReason::EndTurn,
            vec![ContentPart::Text("answer".into())],
        ),
    );
    assert_eq!(step.settled, Some(TurnOutcome::Completed));
    assert!(step.effect.is_none());
    assert!(j.head().unwrap().active.is_none());
}

fn crash_before_model<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let started = run(&mut j, submit("start"));
    let before = j.head().unwrap();
    let mut j = reopen(j);
    assert_eq!(j.head().unwrap(), before);
    let step = run(&mut j, resume("model"));
    assert_ne!(model(&step), model(&started));
    assert_eq!(j.head().unwrap().last_activity_ms, Some(WallMs(100)));
    assert_eq!(
        plan(&j, done(model(&started), StopReason::EndTurn, vec![])),
        Err(MachineError::StaleAttempt),
    );
    finish(&mut j, model(&step));
}

fn unsafe_intent<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 1));
    let mut side_effects = calls(&step).len();
    let mut j = reopen(j);
    let resumed = run(&mut j, resume("model"));
    if let Some(Effect::RunTools { calls, .. }) = &resumed.effect {
        side_effects += calls.len();
    }
    assert_eq!(side_effects, 1);
    assert!(j.all_records().unwrap().iter().any(|rec| matches!(rec.entry,
        Entry::ToolResult { occ, status: ToolStatus::Unknown, .. } if occ == calls(&step)[0].occ
    )));
    finish(&mut j, model(&resumed));
}

fn idempotent_intent<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let auth = |schema, replay| auth_with("model", schema, replay);
    let initial = auth([0; 32], ReplayPolicy::Idempotent);
    let attempt = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("start"),
            authority: initial.clone(),
            wall_ms: WallMs(100),
        },
    ));
    let pending = ContentPart::ToolCall {
        id: "pending".into(),
        name: "tool".into(),
        args: json!({"arg": 2}),
        replay: None,
    };
    let step = run(
        &mut j,
        done(attempt, StopReason::ToolUse, vec![call(), pending]),
    );
    let [first, before] = calls(&step) else {
        panic!("expected two tool calls")
    };
    run(&mut j, observe(first, "already done", None));
    let mut j = reopen(j);
    let rev = j.head().unwrap().rev;
    let mut recovery = resume("model");
    for authority in [
        auth([1; 32], ReplayPolicy::Idempotent),
        auth([0; 32], ReplayPolicy::Unsafe),
        auth_with("changed", [0; 32], ReplayPolicy::Idempotent),
    ] {
        if let Event::Resume {
            authority: target, ..
        } = &mut recovery
        {
            *target = authority;
        }
        assert_eq!(
            plan(&j, recovery.clone()),
            Err(MachineError::AuthorityMismatch)
        );
    }
    assert_eq!(j.head().unwrap().rev, rev);
    if let Event::Resume { authority, .. } = &mut recovery {
        *authority = initial;
    }
    let resumed = run(&mut j, recovery);
    let [after] = calls(&resumed) else {
        panic!("only the pending call should retry")
    };
    assert_eq!(
        after,
        &DispatchedCall {
            generation: 2,
            retry: true,
            ..before.clone()
        }
    );
    assert_eq!(
        plan(&j, observe(before, "late", None)),
        Err(MachineError::StaleGeneration)
    );
    assert_eq!(
        j.head().unwrap().active.unwrap().pending_intents[&after.occ].generation,
        2
    );
    let follow = run(&mut j, observe(after, "done", None));
    finish(&mut j, model(&follow));
}

fn max_tokens(mut j: impl Journal) {
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(
        &mut j,
        done(
            attempt,
            StopReason::MaxTokens,
            vec![ContentPart::Text("partial".into()), reasoning(), call()],
        ),
    );
    assert_eq!(step.settled, Some(TurnOutcome::MaxTokens));
    assert!(step.effect.is_none());
    let records = j.all_records().unwrap();
    let parts = records
        .iter()
        .find_map(|rec| match &rec.entry {
            Entry::AssistantCommitted { msg, .. } => Some(&msg.parts),
            _ => None,
        })
        .unwrap();
    assert_eq!(parts, &[ContentPart::Text("partial".into())]);
    assert!(
        !records
            .iter()
            .any(|rec| matches!(rec.entry, Entry::ToolIntent { .. }))
    );
}

fn steering(mut j: impl Journal) {
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 1));
    let steer = |turn| Event::Steer {
        turn,
        key: Some(RequestKey("steer".into())),
        input: msg("   steer verbatim\n  "),
        wall_ms: WallMs(101),
    };
    let rev = j.head().unwrap().rev;
    assert_eq!(
        plan(&j, steer(TurnId(2))),
        Err(MachineError::StaleTurn {
            expected: TurnId(2),
            active: Some(TurnId(1))
        })
    );
    assert_eq!(j.head().unwrap().rev, rev);
    assert_eq!(run(&mut j, steer(TurnId(1))).receipt, Some(TurnId(1)));
    assert!(plan(&j, steer(TurnId(1))).unwrap().into_plan().is_none());
    let next = run(&mut j, observe(&calls(&step)[0], "done", None));
    let records = j.all_records().unwrap();
    let out = project_messages(&records, &route("provider"), &projection::config(50_000));
    assert_eq!(out.messages[2].role, Role::Tool);
    assert_eq!(out.messages.last(), Some(&msg("   steer verbatim\n  ")));
    finish(&mut j, model(&next));
    let retry = plan(&j, steer(TurnId(1))).unwrap();
    assert_eq!(retry.receipt(), Some(TurnId(1)));
    assert!(matches!(retry, Step::Existing(_)));
}

fn stop_mid_tool<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let attempt = model(&run(&mut j, submit("start")));
    let mut plan = plan(&j, batch(attempt, 3)).unwrap().into_plan().unwrap();
    let mut reference = MemJournal::new(sid());
    run(&mut reference, submit("start"));
    let applied = run(&mut reference, batch(attempt, 3));
    let full = calls(&applied);
    assert_ne!(full[0].call_id, full[1].call_id);
    assert_ne!(full[0].occ, full[1].occ);
    assert_eq!(full[1].occ.idx, 1);
    assert_eq!(full[0].occ.seq, Seq(plan.expected_rev.0 + 1));

    // A manually staged cut leaves the last sibling without a committed dispatch intent.
    plan.entries.pop();
    j.commit(plan).unwrap();
    let target = ion_session::ExecutionId::current(&j.head().unwrap()).unwrap();
    let stop = run(
        &mut j,
        Event::StopRequested {
            target,
            wall_ms: WallMs(110),
        },
    );
    assert_eq!(stop.effect, Some(Effect::CancelActive { turn: TurnId(1) }));
    assert_eq!(stop.settled, None);
    assert!(j.head().unwrap().active.unwrap().stopping);
    assert_eq!(
        self::plan(
            &j,
            Event::Steer {
                turn: TurnId(1),
                key: None,
                input: msg("too late"),
                wall_ms: WallMs(111),
            }
        ),
        Err(MachineError::TurnStopping(TurnId(1)))
    );
    assert!(
        j.all_records()
            .unwrap()
            .iter()
            .any(|rec| matches!(rec.entry,
                Entry::ToolResult { occ, status: ToolStatus::Skipped, .. } if occ == full[2].occ
            ))
    );
    let mut j = reopen(j);
    let first = run(&mut j, observe(&full[1], "cancelled", None));
    assert!(first.effect.is_none());
    assert_eq!(first.settled, None);
    let last = run(&mut j, observe(&full[0], "done", None));
    assert!(last.effect.is_none());
    assert_eq!(last.settled, Some(TurnOutcome::Stopped));
    assert!(j.head().unwrap().active.is_none());
}

fn key_receipt(mut j: impl Journal) {
    let attempt = model(&run(&mut j, submit("start")));
    let receipt = j
        .lookup_key(&RequestKey("request".into()))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.seq, Seq(1));
    assert_eq!(receipt.turn, TurnId(1));
    let again = plan(&j, submit("start")).unwrap();
    assert_eq!(again.receipt(), Some(TurnId(1)));
    assert!(matches!(again.commit(&mut j).unwrap(), Committed::Existing(r) if r == receipt));
    assert_eq!(
        plan(&j, submit("changed")),
        Err(MachineError::KeyConflict(receipt.key.clone()))
    );
    let rev = j.head().unwrap().rev;
    let mut plan = CommitPlan {
        session: j.head().unwrap().session,
        expected_rev: rev,
        entries: vec![Entry::TurnStarted {
            origin: Default::default(),
            turn: TurnId(2),
            key: Some(receipt.key.clone()),
            input: msg("start"),
            wall_ms: WallMs(200),
        }],
    };
    assert_eq!(
        j.commit(plan.clone()),
        Ok(CommitOutcome::Existing(receipt.clone()))
    );
    if let Entry::TurnStarted { input, .. } = &mut plan.entries[0] {
        *input = msg("changed");
    }
    assert_eq!(
        j.commit(plan.clone()),
        Err(JournalError::KeyConflict {
            key: receipt.key.clone()
        })
    );
    finish(&mut j, attempt);
    if let Entry::TurnStarted { key, .. } = &mut plan.entries[0] {
        *key = None;
    }
    assert!(matches!(j.commit(plan), Err(JournalError::StaleRev { .. })));
    let ended = j.lookup_key(&receipt.key).unwrap().unwrap();
    assert_eq!(ended.ended, Some(TurnOutcome::Completed));
    assert_eq!(ended.input_hash, receipt.input_hash);
}
