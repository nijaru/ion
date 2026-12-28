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
fn lost_intent_ack_releases_no_work_and_resume_reports_unknown() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let step = plan(&j, batch(attempt, 1)).unwrap();
    j.fail_next_uncertain();
    assert!(matches!(
        step.commit(&mut j),
        Err(JournalError::CommitUncertain(_))
    ));
    let mut j = j.reopen();
    let records = j.all_records().unwrap();
    let Entry::ToolIntent {
        occ,
        replay: ReplayPolicy::Unsafe,
        ..
    } = &records.last().unwrap().entry
    else {
        panic!("intent must survive the lost acknowledgement");
    };
    let resumed = run(&mut j, resume("model"));
    assert!(matches!(
        resumed.effect.as_ref(),
        Some(Effect::CallModel { .. })
    ));
    assert!(resumed.records.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { occ: result, status: ToolStatus::Unknown, .. } if result == occ)));
}

#[test]
fn duplicate_at_commit_does_not_release_a_second_model_call() {
    let mut j = MemJournal::new(sid());
    let pending = plan(&j, submit("start")).unwrap();
    let first = run(&mut j, submit("start"));
    assert!(matches!(pending.commit(&mut j).unwrap(),
        Committed::Existing(r) if Some(r.turn) == first.receipt));
    assert_eq!(j.all_records().unwrap(), first.records);
}

#[test]
fn clean_failure_and_commit_uncertain() {
    let mut j = MemJournal::new(sid());
    let plan = plan(&j, submit("start")).unwrap().into_plan().unwrap();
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
    let key = RequestKey("request".into());
    assert_eq!(j.head(), Err(JournalError::Fenced));
    assert_eq!(j.lookup_key(&key), Err(JournalError::Fenced));
    assert_eq!(j.records_from(Seq(0), 1), Err(JournalError::Fenced));
    assert_eq!(j.public_page(Seq(0), 1), Err(JournalError::Fenced));
    assert_eq!(j.all_records(), Err(JournalError::Fenced));
    let j = j.reopen();
    let receipt = j.lookup_key(&key).unwrap().unwrap();
    let mut clean = MemJournal::new(sid());
    clean.commit(plan).unwrap();
    assert_eq!(Some(receipt), clean.lookup_key(&key).unwrap());
    assert_eq!(
        super::plan(&j, submit("changed")),
        Err(MachineError::KeyConflict(key))
    );
}

#[test]
fn memory_observations_require_sealed_artifacts_before_publication() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 1));
    let span = j
        .write_artifact(ArtifactId("capture".into()), vec![1], true)
        .unwrap();
    let before = j.head().unwrap();
    let mut missing = span.clone();
    missing.id = ArtifactId("missing".into());
    let mut forged = span.clone();
    forged.complete = false;
    for invalid in [missing, forged] {
        let proposed = plan(&j, observe(&calls(&step)[0], "done", Some(invalid))).unwrap();
        assert!(matches!(
            proposed.commit(&mut j),
            Err(JournalError::Storage(_))
        ));
        assert_eq!(j.head().unwrap(), before);
    }
    run(&mut j, observe(&calls(&step)[0], "done", Some(span)));
}

#[test]
fn mem_journal_bounds_artifacts_and_indexes_keys() {
    let mut j = MemJournal::new(sid());
    let id = |i| ArtifactId(format!("capture-{i}"));
    let cap = MemJournal::ARTIFACT_LIMIT;
    let span = j.write_artifact(id(0), vec![7; cap + 1], true).unwrap();
    assert_eq!(span.bytes, cap as u64);
    assert!(!span.complete);
    assert_eq!(j.artifact(&id(0)).unwrap(), vec![7; cap]);

    for i in 1..1_000 {
        let raw = if i < 32 { vec![0; cap] } else { vec![0; 10] };
        j.write_artifact(id(i), raw, true).unwrap();
    }
    assert!(j.artifact(&id(0)).is_none());
    assert!(j.artifact(&id(999)).is_some());
    let bytes: usize = (0..1_000)
        .filter_map(|i| j.artifact(&id(i)))
        .map(<[u8]>::len)
        .sum();
    assert!(bytes <= 32 * 1024 * 1024);

    let retry = plan(&j, submit("start")).unwrap().into_plan().unwrap();
    let key = RequestKey("request".into());
    j.fail_next_clean();
    assert!(j.commit(retry.clone()).is_err());
    assert_eq!(j.lookup_key(&key).unwrap(), None);
    let attempt = model(&run(&mut j, submit("start")));
    let steer = RequestKey("steer".into());
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: Some(steer.clone()),
            input: msg("queued"),
            wall_ms: WallMs(110),
        },
    );
    let rec = j.lookup_key(&steer).unwrap().unwrap();
    assert_eq!(rec.ended, None);
    let next = run(&mut j, done(attempt, StopReason::EndTurn, vec![]));
    finish(&mut j, model(&next));
    let mut j = j.reopen();
    assert_eq!(
        j.lookup_key(&steer).unwrap().unwrap().ended,
        Some(TurnOutcome::Completed)
    );
    assert_eq!(
        j.commit(retry).unwrap(),
        CommitOutcome::Existing(j.lookup_key(&key).unwrap().unwrap())
    );
    assert_eq!(j.artifact(&id(999)), Some(&[0; 10][..]));
}
