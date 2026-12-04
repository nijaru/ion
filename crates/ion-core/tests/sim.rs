#![cfg(test)]

#[path = "sim/projection.rs"]
mod projection;
#[cfg(feature = "sqlite")]
#[path = "sim/sqlite.rs"]
mod sqlite;

use ion_core::*;
use ion_wire::{
    ContentPart, Message, ModelId, ModelRef, OpaqueSig, ProviderId, Response, Role, StopReason,
};
use serde_json::json;

fn sid() -> SessionId {
    SessionId("simulation".into())
}

fn auth(name: &str) -> Authority {
    Authority::new(
        ModelRef {
            provider: ProviderId("provider".into()),
            model: ModelId(name.into()),
        },
        vec!["tool".into()],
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
        authority: auth(model),
        wall_ms: WallMs(90),
    }
}

fn plan(j: &impl Journal, ev: Event) -> Result<Step, MachineError> {
    TurnMachine::step(&j.head().unwrap(), &j.all_records().unwrap(), ev)
}

fn run(j: &mut impl Journal, ev: Event) -> Step {
    let mut step = plan(j, ev).unwrap();
    if let Some(plan) = step.plan.take() {
        j.commit(plan).unwrap();
    }
    step
}

fn model(step: &Step) -> AttemptId {
    let [Effect::CallModel { attempt, .. }] = step.effects.as_slice() else {
        panic!("expected one model dispatch: {:?}", step.effects);
    };
    *attempt
}

fn calls(step: &Step) -> &[DispatchedCall] {
    let [Effect::RunTools { calls, .. }] = step.effects.as_slice() else {
        panic!("expected one tool dispatch: {:?}", step.effects);
    };
    calls
}

fn done(attempt: AttemptId, stop: StopReason, parts: Vec<ContentPart>) -> Event {
    Event::ModelDone {
        attempt,
        resp: Response {
            parts,
            stop,
            usage: None,
            response_id: None,
        },
        replay_for: Vec::new(),
        wall_ms: WallMs(130),
    }
}

fn call() -> ContentPart {
    ContentPart::ToolCall {
        id: "provider may reuse this ID".into(),
        name: "tool".into(),
        args: json!({"arg": 1}),
    }
}

fn reasoning() -> ContentPart {
    ContentPart::Reasoning {
        text: "private analysis".into(),
        sig: Some(OpaqueSig {
            provider: ProviderId("provider".into()),
            payload: json!("signature"),
        }),
    }
}

fn batch(attempt: AttemptId, replay: ReplayPolicy, n: usize) -> Event {
    let mut ev = done(attempt, StopReason::ToolUse, vec![call(); n]);
    if let Event::ModelDone { replay_for, .. } = &mut ev {
        replay_for.push(("tool".into(), replay));
    }
    ev
}

fn observe(call: &DispatchedCall, view: &str, artifact: Option<ArtifactRef>) -> Event {
    Event::ToolObserved {
        occ: call.occ,
        call_id: call.call_id.clone(),
        tool: call.tool.clone(),
        status: ToolStatus::Ok,
        model_view: view.into(),
        artifact,
        images: Vec::new(),
        wall_ms: WallMs(120),
    }
}

fn finish(j: &mut impl Journal, attempt: AttemptId) {
    let step = run(
        j,
        done(
            attempt,
            StopReason::EndTurn,
            vec![ContentPart::Text("answer".into())],
        ),
    );
    assert_eq!(step.settled, Some(TurnOutcome::Completed));
    assert!(step.effects.is_empty());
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
    let step = run(&mut j, batch(attempt, ReplayPolicy::Unsafe, 1));
    let mut side_effects = calls(&step).len();
    let mut j = reopen(j);
    let resumed = run(&mut j, resume("model"));
    for effect in &resumed.effects {
        if let Effect::RunTools { calls, .. } = effect {
            side_effects += calls.len();
        }
    }
    assert_eq!(side_effects, 1);
    assert!(j.all_records().unwrap().iter().any(|rec| matches!(rec.entry,
        Entry::ToolResult { occ, status: ToolStatus::Unknown, .. } if occ == calls(&step)[0].occ
    )));
    finish(&mut j, model(&resumed));
}

fn idempotent_intent<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, ReplayPolicy::Idempotent, 1));
    let mut j = reopen(j);
    let rev = j.head().unwrap().rev;
    assert_eq!(
        plan(&j, resume("changed")),
        Err(MachineError::AuthorityMismatch)
    );
    assert_eq!(j.head().unwrap().rev, rev);
    let resumed = run(&mut j, resume("model"));
    assert_eq!(calls(&step), calls(&resumed));
    let follow = run(&mut j, observe(&calls(&resumed)[0], "done", None));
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
    assert!(step.effects.is_empty());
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
    let step = run(&mut j, batch(attempt, ReplayPolicy::Unsafe, 1));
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
    assert!(plan(&j, steer(TurnId(1))).unwrap().plan.is_none());
    let next = run(&mut j, observe(&calls(&step)[0], "done", None));
    let records = j.all_records().unwrap();
    let out = project_messages(
        &records,
        &ProviderId("provider".into()),
        &projection::config(50_000),
    );
    assert_eq!(out.messages[2].role, Role::Tool);
    assert_eq!(out.messages.last(), Some(&msg("   steer verbatim\n  ")));
    finish(&mut j, model(&next));
    assert_eq!(
        plan(&j, steer(TurnId(1))),
        Err(MachineError::StaleTurn {
            expected: TurnId(1),
            active: None
        })
    );
}

fn stop_mid_tool<J: Journal>(mut j: J, reopen: impl Fn(J) -> J) {
    let attempt = model(&run(&mut j, submit("start")));
    let mut step = plan(&j, batch(attempt, ReplayPolicy::Unsafe, 3)).unwrap();
    let mut plan = step.plan.take().unwrap();
    let full = calls(&step);
    assert_eq!(full[0].call_id, full[1].call_id);
    assert_ne!(full[0].occ, full[1].occ);
    assert_eq!(full[1].occ.idx, 1);
    assert_eq!(full[0].occ.seq, Seq(plan.expected_rev.0 + 1));

    // A manually staged cut leaves the last sibling without a committed dispatch intent.
    plan.entries.pop();
    j.commit(plan).unwrap();
    let stop = run(
        &mut j,
        Event::StopRequested {
            wall_ms: WallMs(110),
        },
    );
    assert_eq!(stop.effects, [Effect::CancelActive { turn: TurnId(1) }]);
    assert_eq!(stop.settled, None);
    assert!(j.head().unwrap().active.unwrap().stopping);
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
    assert!(first.effects.is_empty());
    assert_eq!(first.settled, None);
    let last = run(&mut j, observe(&full[0], "done", None));
    assert!(last.effects.is_empty());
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
    assert_eq!(again.receipt, Some(TurnId(1)));
    assert!(again.plan.is_none());
    assert!(again.effects.is_empty());
    assert_eq!(
        plan(&j, submit("changed")),
        Err(MachineError::KeyConflict(receipt.key.clone()))
    );
    let rev = j.head().unwrap().rev;
    let mut plan = CommitPlan {
        expected_rev: rev,
        entries: vec![Entry::TurnStarted {
            turn: TurnId(2),
            key: Some(receipt.key.clone()),
            input: msg("start"),
            wall_ms: WallMs(200),
        }],
    };
    assert_eq!(j.commit(plan.clone()), Ok(rev));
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
    assert!(matches!(j.commit(plan), Err(JournalError::StaleRev { .. })));
    let ended = j.lookup_key(&receipt.key).unwrap().unwrap();
    assert_eq!(ended.ended, Some(TurnOutcome::Completed));
    assert_eq!(ended.input_hash, receipt.input_hash);
}

mod mem {
    use super::*;

    #[test]
    fn resume_before_model() {
        crash_before_model(MemJournal::new(sid()), |j| j.reopen());
    }

    #[test]
    fn unknown_unsafe_effect() {
        unsafe_intent(MemJournal::new(sid()), |j| j.reopen());
    }

    #[test]
    fn idempotent_recovery() {
        idempotent_intent(MemJournal::new(sid()), |j| j.reopen());
    }

    #[test]
    fn truncated_output() {
        max_tokens(MemJournal::new(sid()));
    }

    #[test]
    fn steer_during_tools() {
        steering(MemJournal::new(sid()));
    }

    #[test]
    fn stop_and_join() {
        stop_mid_tool(MemJournal::new(sid()), |j| j.reopen());
    }

    #[test]
    fn request_keys() {
        key_receipt(MemJournal::new(sid()));
    }

    #[test]
    fn clean_failure_and_commit_uncertain() {
        let mut j = MemJournal::new(sid());
        let plan = plan(&j, submit("start")).unwrap().plan.unwrap();
        j.fail_next_clean();
        assert!(matches!(
            j.commit(plan.clone()),
            Err(JournalError::Storage(_))
        ));
        assert_eq!(j.head().unwrap().rev, Seq(0));
        j.fail_next_uncertain();
        assert!(matches!(
            j.commit(plan.clone()),
            Err(JournalError::CommitUncertain(_))
        ));
        assert_eq!(j.commit(plan.clone()), Err(JournalError::Fenced));
        let j = j.reopen();
        let key = RequestKey("request".into());
        let receipt = j.lookup_key(&key).unwrap().unwrap();
        let mut clean = MemJournal::new(sid());
        clean.commit(plan).unwrap();
        assert_eq!(Some(receipt), clean.lookup_key(&key).unwrap());
        assert_eq!(
            super::plan(&j, submit("changed")),
            Err(MachineError::KeyConflict(key))
        );
    }
}

#[test]
fn model_completion_after_stop_never_dispatches_tools() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("keep going"),
            wall_ms: WallMs(105),
        },
    );
    let stop = run(
        &mut j,
        Event::StopRequested {
            wall_ms: WallMs(110),
        },
    );
    assert_eq!(stop.effects, [Effect::CancelActive { turn: TurnId(1) }]);
    assert_eq!(stop.settled, None);

    let text = ContentPart::Text("partial answer".into());
    let step = run(
        &mut j,
        done(
            attempt,
            StopReason::ToolUse,
            vec![text.clone(), reasoning(), call()],
        ),
    );
    assert!(step.effects.is_empty());
    assert_eq!(step.settled, Some(TurnOutcome::Stopped));
    let records = j.all_records().unwrap();
    let [
        Record {
            entry: Entry::AssistantCommitted { msg, .. },
            ..
        },
        Record {
            entry:
                Entry::TurnEnded {
                    outcome: TurnOutcome::Stopped,
                    wall_ms: WallMs(130),
                    ..
                },
            ..
        },
    ] = &records[records.len() - 2..]
    else {
        panic!("expected assistant text and Stopped");
    };
    assert_eq!(msg.parts, [text]);
    assert!(
        !records
            .iter()
            .any(|rec| matches!(rec.entry, Entry::ToolIntent { .. }))
    );
    let head = j.head().unwrap();
    assert!(head.active.is_none());
    assert_eq!(head.last_activity_ms, Some(WallMs(130)));
}
