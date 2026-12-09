use super::*;

/// Commits the driver's plan into a real journal so the record sequence can be
/// compared against an in-process run.
fn land(j: &mut MemJournal, step: &Step) {
    if let Some(plan) = step.plan.clone() {
        assert!(matches!(j.commit(plan).unwrap(), CommitOutcome::Applied(_)));
    }
}

/// Serialize, drop, deserialize: the hosted-shell suspension round-trip.
fn round_trip(st: DriverState) -> DriverState {
    let doc = serde_json::to_string(&st).unwrap();
    drop(st);
    serde_json::from_str(&doc).unwrap()
}

fn answer(attempt: AttemptId) -> Event {
    done_for(
        TurnId(1),
        attempt,
        StopReason::EndTurn,
        vec![ContentPart::Text("answer".into())],
    )
}

/// A full multi-tool turn driven across serialized round-trips — including a
/// drop right after the tool batch dispatches and a drop mid-batch — must land
/// the same commits as the in-process run.
#[test]
fn a_multi_tool_turn_survives_serialized_round_trips() {
    let mut base = MemJournal::new(sid());
    let s = run(&mut base, submit("do work"));
    let s = run(&mut base, batch(model(&s), 2));
    let dispatched = calls(&s).to_vec();
    assert_eq!(dispatched.len(), 2);
    for call in &dispatched {
        run(&mut base, observe(call, "ok", None));
    }
    finish(&mut base, AttemptId(2));
    let expected = base.all_records().unwrap();

    let mut st = DriverState::new(sid());
    let mut drv = MemJournal::new(sid());

    let s = Driver::advance(&mut st, submit("do work")).unwrap();
    assert!(Driver::suspends(&s));
    land(&mut drv, &s);
    st = round_trip(st);
    assert_eq!(st.head(), drv.head().unwrap());

    let s = Driver::advance(&mut st, batch(model(&s), 2)).unwrap();
    assert!(Driver::suspends(&s));
    land(&mut drv, &s);
    // Mid-turn drop: suspend right after the tool batch was dispatched.
    st = round_trip(st);
    assert_eq!(st.head(), drv.head().unwrap());
    assert!(matches!(
        s.effects.as_slice(),
        [Effect::RunTools { calls, .. }] if calls.len() == 2
    ));

    let s = Driver::advance(&mut st, observe(&dispatched[0], "ok", None)).unwrap();
    assert!(!Driver::suspends(&s));
    land(&mut drv, &s);
    // Second drop, mid-batch: one intent still pending.
    st = round_trip(st);
    assert_eq!(st.head(), drv.head().unwrap());

    let s = Driver::advance(&mut st, observe(&dispatched[1], "ok", None)).unwrap();
    assert!(Driver::suspends(&s));
    assert!(matches!(
        s.effects.as_slice(),
        [Effect::CallModel {
            attempt: AttemptId(2),
            ..
        }]
    ));
    land(&mut drv, &s);
    st = round_trip(st);

    let s = Driver::advance(&mut st, answer(AttemptId(2))).unwrap();
    assert_eq!(s.settled, Some(TurnOutcome::Completed));
    assert!(!Driver::suspends(&s));
    land(&mut drv, &s);

    assert_eq!(drv.all_records().unwrap(), expected);
    assert_eq!(
        ion_core::fold_head(sid(), &expected),
        Ok(st.head()),
        "snapshot head must match the folded journal"
    );
}

/// A hosted shell can take over a live journal mid-turn: adopting the head,
/// serializing, dropping, and resuming yields the same commits as finishing
/// the turn in-process.
#[test]
fn an_adopted_driver_resumes_a_live_journal_mid_turn() {
    let mut base = MemJournal::new(sid());
    let s1 = plan(&base, submit("do work")).unwrap();
    land(&mut base, &s1);
    let s2 = plan(&base, batch(model(&s1), 2)).unwrap();
    land(&mut base, &s2);
    let dispatched = calls(&s2).to_vec();

    // The hosted shell replays the admitted plans into its own journal, adopts
    // the suspended head, and resumes from a serialized snapshot.
    for call in &dispatched {
        run(&mut base, observe(call, "ok", None));
    }

    let mut drv = MemJournal::new(sid());
    land(&mut drv, &s1);
    land(&mut drv, &s2);
    let mut st = round_trip(DriverState::adopt(&drv.head().unwrap()));
    for call in &dispatched {
        let s = Driver::advance(&mut st, observe(call, "ok", None)).unwrap();
        land(&mut drv, &s);
    }
    let s = Driver::advance(&mut st, answer(AttemptId(2))).unwrap();
    assert_eq!(s.settled, Some(TurnOutcome::Completed));
    land(&mut drv, &s);

    finish(&mut base, AttemptId(2));
    assert_eq!(drv.all_records().unwrap(), base.all_records().unwrap());
}
