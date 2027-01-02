use super::*;

pub(super) fn reply(call: &DispatchedCall) -> Event {
    let mut reply = observe(call, "accepted", None);
    let Event::ToolObserved { evidence, .. } = &mut reply else {
        unreachable!()
    };
    *evidence = ToolEvidence::final_reply(call.args.clone());
    reply
}

#[test]
fn a_report_wakes_a_parked_reply_on_delivery_or_recovery() {
    for event in [report(), resume("model")] {
        let mut j = MemJournal::new(sid());
        let call = launch(&mut j);
        let waiting = run(&mut j, reply(&call));
        assert!(waiting.effect.is_none() && waiting.settled.is_none());
        let next = model(&run(&mut j, event));
        finish(&mut j, next);
    }
}

#[test]
fn steering_supersedes_a_terminal_reply_and_survives_reopen() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("answer")));
    let step = run(&mut j, batch(first, 1));
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("correct the answer"),
            wall_ms: WallMs(110),
        },
    );
    let next = model(&run(&mut j, reply(&calls(&step)[0])));
    let mut j = j.reopen();
    let active = j.head().unwrap().active.unwrap();
    assert_eq!(active.in_flight_attempt, Some(next));
    assert!(!active.steer_pending);
    // An intermediate tool round must not finalize the superseded reply either.
    let step = run(&mut j, batch(next, 1));
    let next = model(&run(&mut j, observe(&calls(&step)[0], "checked", None)));
    finish(&mut j, next);
}

fn launch(j: &mut impl Journal) -> DispatchedCall {
    let attempt = model(&run(j, submit("delegate")));
    let step = run(j, batch(attempt, 1));
    let call = calls(&step)[0].clone();
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::Delegated {
            turn: TurnId(1),
            occ: call.occ,
            run: "one".into(),
            session: SessionId("worker".into()),
        }],
    ))
    .unwrap();
    call
}

fn report() -> Event {
    Event::AgentReport {
        preview: None,
        turn: TurnId(1),
        run: "one".into(),
        status: ToolStatus::Ok,
        text: "verified".into(),
        wall_ms: WallMs(160),
    }
}

fn park(j: &mut impl Journal) {
    let call = launch(j);
    let attempt = model(&run(j, observe(&call, "accepted", None)));
    let waiting = run(j, done(attempt, StopReason::EndTurn, vec![]));
    assert!(waiting.effect.is_none() && waiting.settled.is_none());
}

#[test]
fn retrying_a_keyed_parked_steer_returns_the_original_receipt() {
    let mut j = MemJournal::new(sid());
    park(&mut j);
    let key = RequestKey("wake".into());
    let mut wake = plan(
        &j,
        Event::Steer {
            turn: TurnId(1),
            key: Some(key.clone()),
            input: msg("also review"),
            wall_ms: WallMs(140),
        },
    )
    .unwrap()
    .into_plan()
    .unwrap();
    j.commit(wake.clone()).unwrap();
    let head = j.head().unwrap();
    let receipt = j.lookup_key(&key).unwrap().unwrap();
    assert!(matches!(j.commit(wake.clone()), Ok(CommitOutcome::Existing(old)) if old == receipt));
    let Entry::SteeringApplied { turn, .. } = &mut wake.entries[1] else {
        panic!()
    };
    *turn = TurnId(2);
    assert!(matches!(
        j.commit(wake),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap(), head);
}

#[test]
fn input_wakes_a_wait_and_a_late_report_does_not_replace_that_attempt() {
    let mut j = MemJournal::new(sid());
    park(&mut j);
    let step = run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("also review"),
            wall_ms: WallMs(140),
        },
    );
    let attempt = model(&step);
    assert!(run(&mut j, report()).effect.is_none());
    assert!(plan(&j, report()).is_err());
    let next = model(&run(&mut j, done(attempt, StopReason::EndTurn, vec![])));
    finish(&mut j, next);
}

#[test]
fn early_report_never_detaches_an_unacknowledged_launch() {
    let mut j = MemJournal::new(sid());
    let call = launch(&mut j);
    let step = run(&mut j, report());
    assert!(step.effect.is_none());
    let attempt = model(&run(&mut j, observe(&call, "accepted", None)));
    finish(&mut j, attempt);
}

#[test]
fn lost_owner_joins_a_failed_turn_without_another_request() {
    let mut j = MemJournal::new(sid());
    let call = launch(&mut j);
    let attempt = model(&run(&mut j, observe(&call, "accepted", None)));
    let closing = run(&mut j, done(attempt, StopReason::MaxTokens, vec![]));
    assert!(matches!(closing.effect, Some(Effect::CancelActive { .. })));
    assert!(closing.settled.is_none());
    let mut j = j.reopen();
    let end = run(&mut j, resume("model"));
    assert_eq!(end.settled, Some(TurnOutcome::MaxTokens));
    assert!(end.effect.is_none());
}

pub(super) fn cuts<J: Journal>(mut j: J, reopen: impl Fn(J) -> J, ack: bool) {
    park(&mut j);
    if ack {
        // Discard the dispatch: the outcome reached disk but the owner missed its receipt.
        run(&mut j, report());
    }
    let mut j = reopen(j);
    let step = run(&mut j, resume("model"));
    let records = j.all_records().unwrap();
    let statuses: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::AgentReport { status, report, .. } => {
                assert_eq!(report.as_ref().unwrap().tool, "tool");
                Some(*status)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        [if ack {
            ToolStatus::Ok
        } else {
            ToolStatus::Unknown
        }]
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Delegated { .. }))
            .count(),
        1
    );
    assert_eq!(fold_head(sid(), &records).unwrap(), j.head().unwrap());
    assert!(plan(&j, report()).is_err());
    finish(&mut j, model(&step));
}

#[test]
fn crash_either_side_of_report() {
    for ack in [false, true] {
        cuts(MemJournal::new(sid()), |j| j.reopen(), ack);
    }
}
