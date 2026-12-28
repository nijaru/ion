use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

struct Db(PathBuf);

impl Db {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ion-session-sim-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn create(&self) -> SqliteJournal {
        SqliteJournal::open_new(self.0.join("session.db"), sid()).unwrap()
    }

    fn reopen(&self, writer: SqliteJournal) -> SqliteJournal {
        drop(writer);
        SqliteJournal::open_existing(self.0.join("session.db")).unwrap()
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn nested_arguments_and_opaque_data_cannot_break_replay() {
    let db = Db::new();
    let mut j = db.create();
    let attempt = model(&run(&mut j, submit("nested")));
    let nested = |n| (0..n).fold(json!(1), |v, _| serde_json::Value::Array(vec![v]));
    let tool = |n| ContentPart::ToolCall {
        id: "deep".into(),
        name: "tool".into(),
        args: json!({"x":nested(n)}),
        replay: None,
    };
    let before = j.head().unwrap();
    for n in [64, 125] {
        assert!(matches!(
            plan(&j, done(attempt, StopReason::ToolUse, vec![tool(n)])),
            Err(MachineError::InvalidEvent(_))
        ));
        let mut proposal = plan(&j, batch(attempt, 1)).unwrap().into_plan().unwrap();
        let Entry::AssistantCommitted { msg, .. } = &mut proposal.entries[0] else {
            unreachable!()
        };
        msg.parts = vec![tool(n)];
        assert!(matches!(
            j.commit(proposal),
            Err(JournalError::InvalidTransition(_))
        ));
    }
    // Opaque signatures bypass tool validation but still have a stored envelope.
    let mut opaque = reasoning();
    if let ContentPart::Reasoning { sig: Some(sig), .. } = &mut opaque {
        sig.payload = nested(125);
    }
    let step = plan(&j, done(attempt, StopReason::EndTurn, vec![opaque])).unwrap();
    assert!(matches!(
        step.commit(&mut j),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap(), before);
    run(&mut j, done(attempt, StopReason::ToolUse, vec![tool(63)]));
    let expected = j.all_records().unwrap();
    let head = j.head().unwrap();
    let j = db.reopen(j);
    assert_eq!(j.head().unwrap(), head);
    assert_eq!(j.all_records().unwrap(), expected);
    let history = SqliteHistory::open(db.0.join("session.db")).unwrap();
    assert_eq!(history.page(Seq(0), 64).unwrap(), expected);
    let encoded = serde_json::to_vec(&expected).unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<Record>>(&encoded).unwrap(),
        expected
    );
}

#[test]
fn detached_scratch_matches_writer_reopen_and_delegated_reset() {
    let db = Db::new();
    let mut j = db.create();
    let history = SqliteHistory::open(db.0.join("session.db")).unwrap();
    let write = |j: &mut SqliteJournal, value| {
        let authority = Authority::new(
            auth("model").model().clone(),
            vec![ToolFingerprint {
                name: "codemode".into(),
                schema_hash: [0; 32],
                implementation_hash: [0; 32],
                replay: ReplayPolicy::Unsafe,
            }],
            [0; 32],
        );
        let step = run(
            j,
            Event::Operator {
                call: OperatorCall {
                    tool: "codemode".into(),
                    args: json!({}),
                    include_in_context: true,
                },
                authority,
                wall_ms: WallMs(10),
            },
        );
        let mut event = observe(&calls(&step)[0], "done", None);
        let Event::ToolObserved { scratch, .. } = &mut event else {
            unreachable!()
        };
        *scratch = Some(Scratchpad::default().store("key".into(), value).unwrap());
        run(j, event);
    };
    write(&mut j, json!(42));
    let expected = j.head().unwrap();
    assert_eq!(expected.scratch.load("key"), Some(&json!(42)));
    assert_eq!(history.head().unwrap(), expected);
    let mut j = db.reopen(j);
    assert_eq!(j.head().unwrap(), expected);
    let child = db.0.join("child.db");
    let origin = DelegationOrigin {
        parent: sid(),
        occurrence: OccurrenceId {
            seq: Seq(expected.rev.0 + 1),
            idx: 0,
        },
    };
    let mut worker = SqliteJournal::open_delegated_fork(
        &history,
        &child,
        SessionId("worker".into()),
        expected.rev,
        &origin,
        |_| {},
    )
    .unwrap();
    let detached = SqliteHistory::open(&child).unwrap();
    assert_eq!(worker.head().unwrap().scratch, Scratchpad::default());
    assert_eq!(detached.head().unwrap(), worker.head().unwrap());
    write(&mut worker, json!(7));
    let expected = worker.head().unwrap();
    drop(worker);
    assert_eq!(
        SqliteJournal::open_existing(&child)
            .unwrap()
            .head()
            .unwrap(),
        expected
    );
    assert_eq!(detached.head().unwrap(), expected);
    run(&mut j, submit("active"));
    assert_eq!(history.head().unwrap(), j.head().unwrap());
    finish(&mut j, AttemptId(1));
    write(&mut j, serde_json::Value::Null);
    assert_eq!(j.head().unwrap().scratch, Scratchpad::default());
    assert_eq!(history.head().unwrap(), j.head().unwrap());
}

#[test]
fn delegation_recovery_never_redispatches_a_child() {
    for ack in [false, true] {
        let db = Db::new();
        delegation::cuts(db.create(), |j| db.reopen(j), ack);
    }
}

#[test]
fn resume_before_model() {
    let db = Db::new();
    crash_before_model(db.create(), |j| db.reopen(j));
}

#[test]
fn unknown_unsafe_effect() {
    let db = Db::new();
    unsafe_intent(db.create(), |j| db.reopen(j));
}

#[test]
fn idempotent_recovery() {
    let db = Db::new();
    idempotent_intent(db.create(), |j| db.reopen(j));
}

#[test]
fn truncated_output() {
    max_tokens(SqliteJournal::in_memory(sid()).unwrap());
}

#[test]
fn steer_during_tools() {
    steering(SqliteJournal::in_memory(sid()).unwrap());
}

#[test]
fn stop_and_join() {
    let db = Db::new();
    stop_mid_tool(db.create(), |j| db.reopen(j));
}

#[test]
fn request_keys() {
    key_receipt(SqliteJournal::in_memory(sid()).unwrap());
}

#[test]
fn detached_history_and_sealed_artifacts() {
    let db = Db::new();
    let mut j = db.create();
    let path = db.0.join("session.db");
    let history = SqliteHistory::open(&path).unwrap();
    assert!(SqliteJournal::open_existing(&path).is_err());
    assert!(SqliteJournal::open_new(&path, sid()).is_err());
    assert_eq!(history.rev().unwrap(), Seq(0));
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 1));
    let key = ArtifactId("output".into());
    let bytes: Vec<_> = (0..140_000usize).map(|i| (i % 251) as u8).collect();
    let span = j.write_artifact(key.clone(), &bytes, true).unwrap();
    assert_eq!(j.write_artifact(key.clone(), &bytes, true).unwrap(), span);
    assert!(j.write_artifact(key.clone(), b"different", true).is_err());
    let mut forged = span.clone();
    forged.sha256[0] ^= 1;
    let initial_rev = history.rev().unwrap();
    let forged = plan(&j, observe(&calls(&step)[0], "done", Some(forged)))
        .unwrap()
        .into_plan()
        .unwrap();
    assert!(matches!(j.commit(forged), Err(JournalError::Storage(_))));
    assert_eq!(history.rev().unwrap(), initial_rev);
    let next = run(&mut j, observe(&calls(&step)[0], "done", Some(span)));
    let before = history.head().unwrap();
    assert_eq!(before, j.head().unwrap());
    assert_eq!(history.unfinished_turn().unwrap(), before.active);
    assert_eq!(history.page(Seq(0), 1).unwrap()[0].seq, Seq(1));

    drop(j);
    assert_eq!(history.rev().unwrap(), before.rev);
    assert_eq!(
        history.artifact_slice(&key, 65_520, 65_600).unwrap(),
        bytes[65_520..131_120]
    );
    assert_eq!(
        history.artifact_slice(&key, 139_990, 20).unwrap(),
        bytes[139_990..]
    );
    assert!(
        history
            .artifact_slice(&key, u64::MAX, 20)
            .unwrap()
            .is_empty()
    );
    let mut j = SqliteJournal::open_existing(&path).unwrap();
    finish(&mut j, model(&next));
    assert!(history.rev().unwrap() > before.rev);
    assert_eq!(history.page(before.rev, 2).unwrap().len(), 2);
    assert_eq!(history.unfinished_turn().unwrap(), None);
}

#[cfg(unix)]
#[test]
fn hard_links_are_rejected_for_writers_and_history() {
    let db = Db::new();
    drop(db.create());
    let path = db.0.join("session.db");
    let alias = db.0.join("alias.db");
    std::fs::hard_link(&path, &alias).unwrap();
    for path in [path, alias] {
        assert!(
            matches!(SqliteJournal::open_existing(&path), Err(JournalError::Storage(s)) if s.contains("hard-linked"))
        );
        assert!(
            matches!(SqliteHistory::open(&path), Err(JournalError::Storage(s)) if s.contains("hard-linked"))
        );
    }
}

#[test]
fn reopen_rejects_missing_or_corrupt_artifact_chunks() {
    for corrupt in [true, false] {
        let db = Db::new();
        let path = db.0.join("session.db");
        let mut j = db.create();
        let attempt = model(&run(&mut j, submit("start")));
        let step = run(&mut j, batch(attempt, 1));
        let key = ArtifactId("output".into());
        let bytes: Vec<_> = (0..140_000usize).map(|i| (i % 251) as u8).collect();
        let span = j.write_artifact(key.clone(), &bytes, true).unwrap();
        let next = run(&mut j, observe(&calls(&step)[0], "done", Some(span)));
        finish(&mut j, model(&next));
        drop(j);
        let conn = rusqlite::Connection::open(&path).unwrap();
        if corrupt {
            conn.execute(
                "UPDATE artifact_chunks SET data = zeroblob(length(data)) WHERE chunk_idx = 1",
                [],
            )
            .unwrap();
        } else {
            conn.execute("DELETE FROM artifact_chunks WHERE chunk_idx = 1", [])
                .unwrap();
        }
        drop(conn);
        assert!(
            SqliteJournal::open_existing(&path).is_err(),
            "corrupt={corrupt}"
        );
    }
}
