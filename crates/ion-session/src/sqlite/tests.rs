use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};

use super::*;
use crate::journal::AdmissionKind;
use crate::{Authority, Entry, Event, MachineError, TurnId, TurnMachine, WallMs};

#[test]
fn reopen_after_lost_sqlite_acknowledgment() {
    let dir = std::env::temp_dir().join(format!("ion-session-ack-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    let temp = Temp(dir);
    let path = temp.0.join("session.db");
    let mut j = SqliteJournal::open_new(&path, SessionId("sim".into())).unwrap();
    let key = RequestKey("submit".into());
    let submit = |text: &str| Event::Submit {
        key: Some(key.clone()),
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text.into())],
        },
        authority: Authority::new(
            ModelRef {
                provider: ProviderId("provider".into()),
                model: ModelId("model".into()),
            },
            Vec::new(),
            [0; 32],
        ),
        wall_ms: WallMs(10),
    };
    let Event::Submit { input, .. } = submit("start") else {
        panic!("expected admission");
    };
    let plan = TurnMachine::step(&j.head().unwrap(), None, submit("start"))
        .unwrap()
        .into_plan()
        .unwrap();
    j.lose_ack = true;
    assert!(matches!(
        j.commit(plan.clone()),
        Err(JournalError::CommitUncertain(_))
    ));
    assert_eq!(j.commit(plan), Err(JournalError::Fenced));
    assert_eq!(j.head(), Err(JournalError::Fenced));
    assert_eq!(j.lookup_key(&key), Err(JournalError::Fenced));
    assert_eq!(j.records_from(Seq(0), 1), Err(JournalError::Fenced));
    assert_eq!(j.public_page(Seq(0), 1), Err(JournalError::Fenced));
    assert_eq!(j.all_records(), Err(JournalError::Fenced));
    assert_eq!(
        j.write_artifact(ArtifactId("id".into()), b"", true),
        Err(JournalError::Fenced)
    );
    drop(j);

    let mut records = Vec::new();
    let j = SqliteJournal::open_existing_visit(&path, |rec| records.push(rec)).unwrap();
    assert_eq!(records, j.all_records().unwrap());
    let rec = j.lookup_key(&key).unwrap().unwrap();
    assert_eq!(rec.seq, Seq(1));
    assert_eq!(rec.turn, TurnId(1));
    assert_eq!(rec.input_hash, input_hash(AdmissionKind::Start, &input));
    assert_eq!(rec.ended, None);
    let head = j.head().unwrap();
    assert!(matches!(
        TurnMachine::step(&head, Some(&rec), submit("start")).unwrap(),
        crate::Step::Existing(_)
    ));
    assert_eq!(
        TurnMachine::step(&head, Some(&rec), submit("change")),
        Err(MachineError::KeyConflict(key))
    );
}

#[test]
fn indexed_head_matches_full_fold_across_turns() {
    let session = SessionId("sim".into());
    let mut j = SqliteJournal::in_memory(session.clone()).unwrap();
    let check = |j: &SqliteJournal| {
        let full = crate::fold_head(session.clone(), &j.all_records().unwrap()).unwrap();
        assert_eq!(j.head().unwrap(), full);
        assert_eq!(
            read::head(&j.db.unchecked_transaction().unwrap()).unwrap(),
            full
        );
    };
    check(&j);
    for i in 1..=3 {
        let turn = TurnId(i);
        let start = Entry::TurnStarted {
            origin: Default::default(),
            turn,
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("start".into())],
            },
            wall_ms: WallMs(i),
        };
        let resume = Entry::TurnResumed {
            turn,
            authority: Authority::new(
                ModelRef {
                    provider: ProviderId("provider".into()),
                    model: ModelId(format!("model-{i}")),
                },
                Vec::new(),
                [0; 32],
            ),
            generation: 1,
            wall_ms: WallMs(i),
        };
        let stop = Entry::TurnStopRequested {
            turn,
            wall_ms: WallMs(i),
        };
        let end = Entry::TurnEnded {
            turn,
            outcome: crate::TurnOutcome::Stopped,
            wall_ms: WallMs(i + 10),
        };
        let compaction = Entry::Compaction {
            covered_through: Seq(6 * i - 1),
            summary: "summary".into(),
            pinned: Vec::new(),
            recent: vec![],
            recent_inputs: vec![],
            files: Default::default(),
            local_fallback: false,
            proof: None,
        };
        let aborted = Entry::ModelAborted {
            turn,
            attempt: crate::AttemptId(1),
        };
        for entries in [
            vec![start, resume],
            vec![stop],
            vec![aborted, end],
            vec![compaction],
        ] {
            j.commit(CommitPlan::new(&j.head().unwrap(), entries))
                .unwrap();
            check(&j);
        }
    }
}

#[test]
fn detached_header_skips_active_payloads_and_does_not_hold_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let id = SessionId("detached".into());
    let mut db = SqliteJournal::open_new(&path, id.clone()).unwrap();
    let mut plan = keyed_plan(&db);
    let Entry::TurnResumed { authority, .. } = &mut plan.entries[1] else {
        panic!("expected authority at admission");
    };
    *authority = authority.clone().with_cwd("/work");
    db.commit(plan).unwrap();
    let history = SqliteHistory::open(&path).unwrap();
    let hdr = read::SessionHeader {
        session: id,
        rev: db.head().unwrap().rev,
        has_turns: true,
        workspace: Some("/work".into()),
        last_activity_ms: Some(WallMs(1)),
        delegation: None,
    };
    assert_eq!(history.header().unwrap(), hdr);
    drop(db);
    let db = SqliteJournal::open_existing(&path).unwrap();
    db.db
        .execute(
            "UPDATE entries SET body = zeroblob(4096) WHERE kind = 'turn_started'",
            [],
        )
        .unwrap();
    assert!(history.head().is_err());
    assert_eq!(history.header().unwrap(), hdr);
}

#[test]
fn reopen_rejects_corrupt_metadata_and_missing_indexes() {
    let dir = std::env::temp_dir().join(format!("ion-session-corrupt-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let temp = Temp(dir);
    for (i, cmd) in [
        "DROP INDEX entries_turn_kind",
        "UPDATE meta SET last_turn = 100",
        "UPDATE entries SET kind = 'turn_ended' WHERE seq = 1",
        "UPDATE entries SET seq = -1 WHERE seq = 1",
    ]
    .into_iter()
    .enumerate()
    {
        let path = temp.0.join(format!("{i}.db"));
        let mut db = SqliteJournal::open_new(&path, SessionId("test".into())).unwrap();
        let ev = Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("begin".into())],
            },
            authority: Authority::new(
                ModelRef {
                    provider: ProviderId("test".into()),
                    model: ModelId("test".into()),
                },
                Vec::new(),
                [1; 32],
            ),
            wall_ms: WallMs(1),
        };
        let step = TurnMachine::step(&db.head().unwrap(), None, ev).unwrap();
        db.commit(step.into_plan().unwrap()).unwrap();
        db.db.execute_batch(cmd).unwrap();
        drop(db);
        assert!(SqliteJournal::open_existing(&path).is_err(), "{cmd}");
    }
}

#[cfg(unix)]
#[test]
fn writer_lease_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!("ion-session-lock-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("test.db");
    let target = dir.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let out = SqliteJournal::open_or_create(&path, SessionId("test".into()));
    assert!(out.is_err());
    assert!(path.is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn capture_reuse_preserves_explicit_ids_and_checks_existing_bytes() {
    let mut j = SqliteJournal::in_memory(SessionId("test".into())).unwrap();
    let payload = vec![7; 70_000];
    let id = |name: &str| ArtifactId(name.into());
    let full = j
        .seal_capture(id("full"), &payload[..], true, Some(70_000))
        .unwrap();
    let mut other = SqliteJournal::in_memory(SessionId("other".into())).unwrap();
    let elsewhere = other
        .seal_capture(id("full"), &payload[..], true, None)
        .unwrap();
    assert_ne!(full.id, elsewhere.id);
    let small = j
        .seal_capture(id("small"), &payload[..20], true, None)
        .unwrap();
    assert_eq!(small.id, id("small"));
    assert_eq!(
        j.seal_capture(id("again"), &payload[..], true, None)
            .unwrap(),
        full
    );
    assert!(artifact::metadata(&j.db, &id("again")).unwrap().is_none());
    assert!(
        j.seal_capture(id("short"), &payload[..], true, Some(70_001))
            .is_err()
    );
    let partial = j
        .seal_capture(id("prefix"), &payload[..], false, None)
        .unwrap();
    assert_ne!(full.id, partial.id);
    assert!(!partial.complete);
    assert_eq!(
        j.seal_capture(id("more"), &payload[..], false, None)
            .unwrap(),
        partial
    );
    let explicit = j.write_artifact(id("explicit"), &payload, true).unwrap();
    assert_eq!(explicit.id, id("explicit"));
    assert!(j.write_artifact(explicit.id, b"changed", true).is_err());

    j.db.execute(
        "UPDATE artifact_chunks SET data = zeroblob(length(data)) WHERE chunk_idx = 1",
        [],
    )
    .unwrap();
    assert!(
        j.seal_capture(id("corrupt"), &payload[..], true, None)
            .is_err()
    );
}

#[test]
fn artifact_reads_verify_chunks_and_sealing_checks_length() {
    let mut db = SqliteJournal::in_memory(SessionId("test".into())).unwrap();
    let id = ArtifactId("art".into());
    assert!(
        db.seal_artifact(id.clone(), &b"short"[..], true, Some(9))
            .is_err()
    );
    assert!(artifact::metadata(&db.db, &id).unwrap().is_none());
    let buf = vec![7; 70_000];
    db.write_artifact(id.clone(), &buf, true).unwrap();
    assert_eq!(artifact::slice(&db.db, &id, 0, buf.len()).unwrap(), buf);
    db.db
        .execute(
            "UPDATE artifact_chunks SET data = zeroblob(length(data)) WHERE chunk_idx = 1",
            [],
        )
        .unwrap();
    assert!(artifact::slice(&db.db, &id, 0, buf.len()).is_err());
}

#[test]
fn artifact_stages_before_lock_and_busy_does_not_fence() {
    use std::io::{self, Read};

    struct Probe<'a>(Option<&'a Connection>);

    impl Read for Probe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(db) = self.0.take() else {
                return Ok(0);
            };
            db.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
                .map_err(io::Error::other)?;
            buf[0] = 7;
            Ok(1)
        }
    }

    let dir = std::env::temp_dir().join(format!("ion-session-busy-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("test.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("test".into())).unwrap();
    db.db.busy_timeout(Duration::ZERO).unwrap();
    let peer = Connection::open(&path).unwrap();
    peer.busy_timeout(Duration::ZERO).unwrap();
    let id = ArtifactId("probe".into());
    let span = db
        .write_artifact_reader(id.clone(), Probe(Some(&peer)), true)
        .unwrap();
    assert_eq!(span.bytes, 1);
    peer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(
        db.write_artifact(id.clone(), &[7], true),
        Err(JournalError::Busy(_))
    ));
    peer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(db.write_artifact(id, &[7], true).unwrap(), span);
    drop(peer);
    drop(db);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_rejects_triggers_and_empty_aborted_create() {
    let path = std::env::temp_dir().join(format!("ion-session-create-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let dir = Temp(path);
    let path = dir.0.join("session.db");
    let id = SessionId("recovered".into());
    let rollback = dir.0.join("session.db-journal");
    fs::create_dir(&rollback).unwrap();
    assert!(SqliteJournal::open_new(&path, id.clone()).is_err());
    assert!(!path.exists());
    fs::remove_dir(&rollback).unwrap();

    fs::File::create(&path).unwrap();
    let (held, _) = Lease::open(path.clone(), permissions::Open::Existing).unwrap();
    assert!(matches!(
        SqliteJournal::open_or_create(&path, id.clone()),
        Err(JournalError::LeaseHeld)
    ));
    drop(held);
    assert!(SqliteJournal::open_existing(&path).is_err());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let db = SqliteJournal::open_or_create(&path, id.clone()).unwrap();
    assert_eq!(db.head().unwrap(), JournalHead::empty(id.clone()));
    db.db
        .execute_batch(
            "CREATE TRIGGER ignored BEFORE INSERT ON entries BEGIN SELECT raise(IGNORE); END;",
        )
        .unwrap();
    drop(db);
    assert!(matches!(SqliteJournal::open_existing(&path),
        Err(JournalError::Storage(err)) if err.contains("trigger")));
    assert!(SqliteJournal::open_or_create(&path, id).is_err());
}

fn keyed_plan(j: &SqliteJournal) -> CommitPlan {
    let ev = Event::Submit {
        key: Some(RequestKey("original".into())),
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text("start".into())],
        },
        authority: Authority::new(
            ModelRef {
                provider: ProviderId("p".into()),
                model: ModelId("m".into()),
            },
            Vec::new(),
            [0; 32],
        ),
        wall_ms: WallMs(1),
    };
    TurnMachine::step(&j.head().unwrap(), None, ev)
        .unwrap()
        .into_plan()
        .unwrap()
}

#[test]
fn sqlite_reopen_validates_key_and_hash_including_unkeyed_rows() {
    let mut j = SqliteJournal::in_memory(SessionId("indexed".into())).unwrap();
    j.commit(keyed_plan(&j)).unwrap();
    read::verified_head(&j.db, |_| {}).unwrap();
    for sql in [
        "UPDATE journal_tip SET digest = zeroblob(32)",
        "UPDATE entries SET req_key = 'different' WHERE seq = 1",
        "UPDATE entries SET input_hash = zeroblob(32) WHERE seq = 1",
        "UPDATE entries SET req_key = NULL, input_hash = NULL WHERE seq = 1",
        "UPDATE entries SET req_key = 'fake' WHERE seq = 2",
        "UPDATE entries SET input_hash = zeroblob(32) WHERE seq = 2",
    ] {
        j.db.execute_batch("SAVEPOINT tamper").unwrap();
        j.db.execute_batch(sql).unwrap();
        assert!(
            matches!(
                read::verified_head(&j.db, |_| {}),
                Err(JournalError::Storage(_))
            ),
            "{sql}"
        );
        j.db.execute_batch("ROLLBACK TO tamper; RELEASE tamper")
            .unwrap();
    }
}

#[test]
fn unsupported_formats_are_rejected_before_enabling_wal() {
    let dir = tempfile::tempdir().unwrap();
    for version in [2, 3, 4, 258, 259, 260, FORMAT + 1, 516] {
        let path = dir.path().join(format!("{version}.db"));
        let id = SessionId("unsupported".into());
        let j = SqliteJournal::open_new(&path, id.clone()).unwrap();
        j.db.pragma_update(None, "journal_mode", "DELETE").unwrap();
        j.db.execute("UPDATE meta SET format_version = ?1", [version])
            .unwrap();
        drop(j);
        let before = fs::read(&path).unwrap();
        let reject = |err: JournalError| {
            assert!(
                err.to_string()
                    .contains(&format!("unsupported journal format {version}")),
                "{err}"
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(!path.with_extension("db-wal").exists());
            assert!(!path.with_extension("db-shm").exists());
        };
        reject(SqliteHistory::open(&path).err().unwrap());
        reject(SqliteHistory::try_session_id(&path).unwrap_err());
        reject(SqliteJournal::open_existing(&path).err().unwrap());
        reject(SqliteJournal::open_or_create(&path, id).err().unwrap());
    }
}

#[test]
fn unsupported_format_in_wal_is_not_checkpointed_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.db");
    let path = dir.path().join("copy.db");
    let wal = path.with_extension("db-wal");
    let j = SqliteJournal::open_new(&src, SessionId("unsupported".into())).unwrap();
    j.db.execute("UPDATE meta SET format_version = ?1", [FORMAT + 1])
        .unwrap();
    // Simulate a crash with the version change committed only in the WAL.
    fs::copy(&src, &path).unwrap();
    fs::copy(src.with_extension("db-wal"), &wal).unwrap();
    let before = fs::read(&path).unwrap();
    let log = fs::read(&wal).unwrap();
    let err = SqliteJournal::open_existing(&path).err().unwrap();
    assert!(
        err.to_string().contains("unsupported journal format"),
        "{err}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read(&wal).unwrap(), log);
}

#[test]
fn current_format_round_trips_context_after_lost_ack() {
    use ion_ai::{ContextChange, ModelContext, ReplaySource};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut j = SqliteJournal::open_new(&path, SessionId("context".into())).unwrap();
    j.commit(keyed_plan(&j)).unwrap();
    let head = j.head().unwrap();
    let active = head.active.as_ref().unwrap();
    let ctx = ModelContext {
        source: ReplaySource {
            model: active.authority().unwrap().model().clone(),
            api: None,
            scope: None,
        },
        system: vec!["private".into()],
        tools: vec![],
        effort: None,
        disabled: vec![],
        nested: vec![],
        inline_tools: false,
        inline_settings: false,
        validated_tools: false,
        max_output: 512,
    };
    let plan = CommitPlan::new(
        &head,
        vec![Entry::ModelContext {
            turn: active.turn,
            attempt: active.in_flight_attempt.unwrap(),
            change: Some(Box::new(ContextChange::Checkpoint(ctx.clone()))),
        }],
    );
    j.db.execute_batch(
        "CREATE TEMP TRIGGER ignored BEFORE INSERT ON entries BEGIN SELECT raise(IGNORE); END;",
    )
    .unwrap();
    assert!(j.commit(plan.clone()).is_err());
    assert_eq!(read::verified_head(&j.db, |_| {}).unwrap().rev, head.rev);
    j.db.execute_batch("DROP TRIGGER ignored").unwrap();
    j.lose_ack = true;
    assert!(matches!(
        j.commit(plan),
        Err(JournalError::CommitUncertain(_))
    ));
    drop(j);
    let history = SqliteHistory::open(&path).unwrap();
    assert_eq!(history.head().unwrap().model_context.as_deref(), Some(&ctx));
    let j = SqliteJournal::open_existing(&path).unwrap();
    assert_eq!(j.head().unwrap().model_context.as_deref(), Some(&ctx));
}

#[test]
fn sqlite_commit_rolls_back_when_a_write_is_ignored() {
    let mut j = SqliteJournal::in_memory(SessionId("indexed".into())).unwrap();
    let plan = keyed_plan(&j);
    for event in ["INSERT ON entries WHEN new.seq = 2", "UPDATE ON meta"] {
        j.db.execute_batch(&format!(
            "CREATE TEMP TRIGGER ignored BEFORE {event} BEGIN SELECT raise(IGNORE); END;",
        ))
        .unwrap();
        assert!(matches!(
            j.commit(plan.clone()),
            Err(JournalError::Storage(_))
        ));
        assert!(j.all_records().unwrap().is_empty());
        assert_eq!(j.head().unwrap().rev, Seq(0));
        j.db.execute_batch("DROP TRIGGER ignored").unwrap();
    }
    j.commit(plan).unwrap();
}

#[cfg(unix)]
#[test]
fn writer_lease_stays_with_the_database_inode_across_rename_and_unlink() {
    use std::os::unix::fs::MetadataExt;

    let dir = std::env::temp_dir().join(format!("ion-session-inode-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("session.db");
    let moved = dir.join("moved.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("writer".into())).unwrap();
    let hist = SqliteHistory::open(&path).unwrap();
    let plan = keyed_plan(&db);
    db.commit(plan).unwrap();
    let records = hist.page(Seq(0), 32).unwrap();
    assert_eq!(hist.rev().unwrap(), db.head().unwrap().rev);
    assert!(!records.is_empty());
    assert!(matches!(
        SqliteJournal::open_existing(&path),
        Err(JournalError::LeaseHeld)
    ));
    drop(hist);

    fs::rename(&path, &moved).unwrap();
    assert_eq!(db.head(), Err(JournalError::Fenced));
    assert!(matches!(
        SqliteJournal::open_existing(&moved),
        Err(JournalError::LeaseHeld)
    ));
    let file = fs::OpenOptions::new().write(true).open(&moved).unwrap();
    fs::remove_file(&moved).unwrap();
    assert_eq!(file.metadata().unwrap().nlink(), 0);
    assert!(matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)));

    drop(db);
    permissions::lock(&file).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fork_copies_the_settled_prefix_and_rejects_a_mid_turn_cut() {
    let dir = std::env::temp_dir().join(format!("ion-session-fork-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _temp = Temp(dir.clone());
    let src = dir.join("src.db");
    let mut j =
        SqliteJournal::open_or_create_visit(&src, SessionId("src".into()), Some("/root"), |_| {})
            .unwrap();
    assert_eq!(
        j.reopen_state().unwrap().workspace.as_deref(),
        Some("/root")
    );
    let turn = |j: &mut SqliteJournal, i: u64, text: &str| {
        let turn = TurnId(i);
        let auth = || {
            Authority::new(
                ModelRef {
                    provider: ProviderId("provider".into()),
                    model: ModelId("model".into()),
                },
                Vec::new(),
                [0; 32],
            )
        };
        for entries in [
            vec![
                Entry::TurnStarted {
                    origin: Default::default(),
                    turn,
                    key: Some(RequestKey(text.into())),
                    input: Message {
                        role: Role::User,
                        parts: vec![ContentPart::Text(text.into())],
                    },
                    wall_ms: WallMs(i),
                },
                Entry::TurnResumed {
                    turn,
                    authority: auth(),
                    generation: 1,
                    wall_ms: WallMs(i),
                },
            ],
            vec![Entry::TurnStopRequested {
                turn,
                wall_ms: WallMs(i),
            }],
            vec![
                Entry::ModelAborted {
                    turn,
                    attempt: crate::AttemptId(1),
                },
                Entry::TurnEnded {
                    turn,
                    outcome: crate::TurnOutcome::Stopped,
                    wall_ms: WallMs(i + 10),
                },
            ],
        ] {
            j.commit(CommitPlan::new(&j.head().unwrap(), entries))
                .unwrap();
        }
    };
    turn(&mut j, 1, "first");
    let first = j.reopen_state().unwrap().identity();
    j.db.execute("DROP TABLE journal_tip", []).unwrap();
    assert_eq!(j.reopen_state().unwrap().identity(), first);
    j.write_artifact(ArtifactId("art".into()), b"payload", true)
        .unwrap();
    turn(&mut j, 2, "second");
    let source_records = j.all_records().unwrap();
    assert_eq!(source_records.len(), 10);

    let history = SqliteHistory::open(&src).unwrap();
    let cut = history.fork_cut(Seq(5)).unwrap();
    assert_eq!(cut.digest, first.digest);
    assert_eq!(
        history.fork_cut(Seq(10)).unwrap().digest,
        j.reopen_state().unwrap().digest
    );
    let identity = |seq| history.fork_identity(SessionId("fork".into()), Seq(seq));
    // The head has settled, but the prefix may end during either turn.
    for seq in [1, 2, 4, 6, 7, 9] {
        assert!(matches!(
            identity(seq),
            Err(JournalError::InvalidTransition(_))
        ));
    }
    for seq in [0, 5, 10] {
        assert_eq!(identity(seq).unwrap().cut, ReopenCut::Idle);
    }
    let child = dir.join("worker.db");
    let fork_child = |parent, seq| {
        SqliteJournal::open_delegated_fork(
            &history,
            &child,
            SessionId("worker".into()),
            cut.through,
            &crate::DelegationOrigin {
                parent,
                occurrence: crate::OccurrenceId { seq, idx: 0 },
            },
            |_| {},
        )
    };
    assert!(fork_child(SessionId("other".into()), Seq(8)).is_err());
    assert!(fork_child(cut.session.clone(), cut.through).is_err());
    assert!(!child.exists());
    let worker = fork_child(cut.session.clone(), Seq(8)).unwrap();
    assert!(matches!(
        SqliteJournal::open_existing(&child),
        Err(JournalError::LeaseHeld)
    ));
    drop(worker);
    // A crash before the first child admission cannot import a previous
    // parent tool selection, route, workspace or keyed receipt on resume.
    let worker = SqliteJournal::open_existing(&child).unwrap();
    let saved = worker.reopen_state().unwrap();
    assert_eq!(saved.delegation.unwrap().parent, cut.session);
    assert_eq!(saved.head.rev, cut.through);
    assert!(saved.last_authority.is_none());
    assert!(saved.workspace.is_none());
    assert!(saved.model.is_none());
    assert!(
        worker
            .lookup_key(&RequestKey("first".into()))
            .unwrap()
            .is_none()
    );
    drop(worker);
    let dst = dir.join("fork.db");
    let head = SqliteJournal::fork_journal(&src, &dst, SessionId("fork".into()), &cut).unwrap();
    assert_eq!(head.session, SessionId("fork".into()));
    assert_eq!(head.rev, Seq(5));
    assert!(head.active.is_none());
    let mut forked = SqliteJournal::open_existing(&dst).unwrap();
    assert_eq!(
        forked.all_records().unwrap().as_slice(),
        &source_records[..5]
    );
    assert!(
        artifact::metadata(&forked.db, &ArtifactId("art".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        forked
            .lookup_key(&RequestKey("first".into()))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        SqliteHistory::open(&dst).unwrap().lineage().unwrap().parent,
        Some(cut.clone())
    );
    turn(&mut forked, 2, "first");
    assert_eq!(
        forked
            .lookup_key(&RequestKey("first".into()))
            .unwrap()
            .unwrap()
            .turn,
        TurnId(2)
    );
    drop(forked);
    assert!(SqliteJournal::open_existing(&dst).is_ok());
    assert_eq!(j.head().unwrap().rev, Seq(10));
    assert_eq!(j.all_records().unwrap(), source_records);
    drop(j);

    let src_sigs = SqliteHistory::open(&src)
        .unwrap()
        .settled_signatures(Seq(10))
        .unwrap();
    let fork_sigs = SqliteHistory::open(&dst)
        .unwrap()
        .settled_signatures(Seq(10))
        .unwrap();
    assert_eq!(src_sigs.len(), 2);
    assert_eq!(fork_sigs[0], src_sigs[0]);
    assert_ne!(fork_sigs[1], src_sigs[1]);

    let mid = dir.join("mid.db");
    assert!(matches!(
        SqliteJournal::fork_journal(
            &src,
            &mid,
            SessionId("mid".into()),
            &history.fork_cut(Seq(7)).unwrap(),
        ),
        Err(JournalError::InvalidTransition(_))
    ));
    assert!(!mid.exists());

    let empty = dir.join("empty.db");
    let head = SqliteJournal::fork_journal(
        &src,
        &empty,
        SessionId("empty".into()),
        &history.fork_cut(Seq(0)).unwrap(),
    )
    .unwrap();
    assert_eq!(head.rev, Seq(0));
    assert!(head.active.is_none());
    assert_eq!(
        SqliteHistory::open(&empty)
            .unwrap()
            .header()
            .unwrap()
            .workspace
            .as_deref(),
        Some("/root")
    );

    let failed = dir.join("failed.db");
    let err =
        SqliteJournal::fork_with_commit(&src, &failed, SessionId("failed".into()), &cut, |tx| {
            tx.execute_batch(
                "PRAGMA defer_foreign_keys = ON;
                 INSERT INTO artifact_chunks VALUES ('missing', 0, x'00');",
            )
            .unwrap();
            let err = tx.commit().unwrap_err();
            assert_eq!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            );
            Err(err)
        })
        .unwrap_err();
    assert!(matches!(err, JournalError::CommitUncertain(_)));
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(!dir.join(format!("failed.db{suffix}")).exists());
    }

    let unknown = dir.join("unknown.db");
    let err =
        SqliteJournal::fork_with_commit(&src, &unknown, SessionId("unknown".into()), &cut, |tx| {
            tx.execute("UPDATE meta SET format_version = 0", [])
                .unwrap();
            tx.commit().unwrap();
            Err(rusqlite::Error::InvalidQuery)
        })
        .unwrap_err();
    assert!(matches!(err, JournalError::CommitUncertain(_)));
    assert!(unknown.exists());
    assert!(SqliteHistory::open(&unknown).is_err());

    let lost = dir.join("lost.db");
    let head = SqliteJournal::fork_with_commit(&src, &lost, SessionId("lost".into()), &cut, |tx| {
        tx.commit().unwrap();
        Err(rusqlite::Error::InvalidQuery)
    })
    .unwrap();
    assert_eq!(head.rev, cut.through);
    assert_eq!(
        SqliteJournal::open_existing(&lost)
            .unwrap()
            .head()
            .unwrap()
            .rev,
        head.rev
    );

    // A pending marker alone cannot authorize deletion of a populated fork.
    let fork_id = SessionId("fork".into());
    let dst_conn = Connection::open(&dst).unwrap();
    assert!(matches!(
        read::fork_state(&dst_conn, &fork_id, &cut).unwrap(),
        read::ForkState::Published(head) if head.rev.0 >= 5
    ));
    dst_conn
        .execute("UPDATE meta SET format_version = 0 WHERE id = 1", [])
        .unwrap();
    assert!(SqliteHistory::open(&dst).is_err());
    assert!(read::fork_state(&dst_conn, &fork_id, &cut).is_err());
    dst_conn
        .execute("UPDATE meta SET format_version = ?1 WHERE id = 1", [FORMAT])
        .unwrap();
    dst_conn
        .execute("UPDATE fork_origin SET digest = zeroblob(32)", [])
        .unwrap();
    assert!(read::fork_state(&dst_conn, &fork_id, &cut).is_err());
}

#[test]
fn fork_rejects_a_tampered_source_row() {
    let dir = std::env::temp_dir().join(format!("ion-session-fork-tamper-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _temp = Temp(dir.clone());
    let src = dir.join("src.db");
    let mut j = SqliteJournal::open_new(&src, SessionId("src".into())).unwrap();
    let turn = TurnId(1);
    for entries in [
        vec![
            Entry::TurnStarted {
                origin: Default::default(),
                turn,
                key: Some(RequestKey("first".into())),
                input: Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text("first".into())],
                },
                wall_ms: WallMs(1),
            },
            Entry::TurnResumed {
                turn,
                authority: Authority::new(
                    ModelRef {
                        provider: ProviderId("provider".into()),
                        model: ModelId("model".into()),
                    },
                    Vec::new(),
                    [0; 32],
                ),
                generation: 1,
                wall_ms: WallMs(1),
            },
        ],
        vec![Entry::TurnStopRequested {
            turn,
            wall_ms: WallMs(1),
        }],
        vec![
            Entry::ModelAborted {
                turn,
                attempt: crate::AttemptId(1),
            },
            Entry::TurnEnded {
                turn,
                outcome: crate::TurnOutcome::Stopped,
                wall_ms: WallMs(2),
            },
        ],
    ] {
        j.commit(CommitPlan::new(&j.head().unwrap(), entries))
            .unwrap();
    }
    drop(j);

    let conn = Connection::open(&src).unwrap();
    conn.execute("UPDATE entries SET req_key = 'forged' WHERE seq = 1", [])
        .unwrap();
    drop(conn);

    let history = SqliteHistory::open(&src).unwrap();
    let cut = history.fork_cut(Seq(5)).unwrap();
    let dst = dir.join("fork.db");
    assert!(matches!(
        SqliteJournal::fork_journal(&src, &dst, SessionId("fork".into()), &cut),
        Err(JournalError::Storage(_))
    ));
    assert!(!dst.exists());
}

#[test]
fn delegated_journal_persists_origin_and_rejects_self_or_conflicting_lineage() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let origin = crate::DelegationOrigin {
        parent: SessionId("parent-1".into()),
        occurrence: crate::OccurrenceId {
            seq: Seq(7),
            idx: 2,
        },
    };
    assert!(matches!(
        SqliteJournal::open_new_delegated(
            dir.join("self.db"),
            SessionId("parent-1".into()),
            None,
            origin.clone(),
        ),
        Err(JournalError::Storage(_))
    ));
    assert!(matches!(
        SqliteJournal::open_new_delegated(
            dir.join("empty.db"),
            SessionId("child-1".into()),
            None,
            crate::DelegationOrigin {
                parent: SessionId(String::new()),
                occurrence: origin.occurrence,
            },
        ),
        Err(JournalError::Storage(_))
    ));

    let path = dir.join("child.db");
    let db = SqliteJournal::open_new_delegated(
        &path,
        SessionId("child-1".into()),
        Some("/tmp/work"),
        origin.clone(),
    )
    .unwrap();
    drop(db);

    let history = SqliteHistory::open(&path).unwrap();
    assert_eq!(history.header().unwrap().delegation, Some(origin.clone()));
    assert_eq!(history.reopen_state().unwrap().delegation, Some(origin));
    drop(history);

    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO fork_origin (id, parent_session_id, root_session_id, parent_revision, digest)
         VALUES (1, 'other', 'other', 0, zeroblob(32))",
        [],
    )
    .unwrap();
    drop(conn);
    assert!(matches!(
        SqliteJournal::open_existing(&path),
        Err(JournalError::Storage(_))
    ));
}
