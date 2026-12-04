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
