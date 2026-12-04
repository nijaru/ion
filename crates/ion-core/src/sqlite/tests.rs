use ion_wire::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};

use super::*;
use crate::{AdmissionKind, Authority, Event, MachineError, TurnId, TurnMachine, WallMs};

#[test]
fn reopen_after_lost_sqlite_acknowledgment() {
    let dir = std::env::temp_dir().join(format!("ion-core-ack-{}", std::process::id()));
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
        ),
        wall_ms: WallMs(10),
    };
    let Event::Submit { input, .. } = submit("start") else {
        panic!("expected admission");
    };
    let plan = TurnMachine::step(&j.head().unwrap(), None, submit("start"))
        .unwrap()
        .plan
        .unwrap();
    j.lose_ack = true;
    assert!(matches!(
        j.commit(plan.clone()),
        Err(JournalError::CommitUncertain(_))
    ));
    assert_eq!(j.commit(plan), Err(JournalError::Fenced));
    assert_eq!(
        j.write_artifact(ArtifactId("id".into()), b"", true),
        Err(JournalError::Fenced)
    );
    drop(j);

    let j = SqliteJournal::open_existing(&path).unwrap();
    let rec = j.lookup_key(&key).unwrap().unwrap();
    assert_eq!(rec.seq, Seq(1));
    assert_eq!(rec.turn, TurnId(1));
    assert_eq!(rec.input_hash, input_hash(AdmissionKind::Start, &input));
    assert_eq!(rec.ended, None);
    let head = j.head().unwrap();
    assert!(
        TurnMachine::step(&head, Some(&rec), submit("start"))
            .unwrap()
            .effects
            .is_empty()
    );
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
        assert_eq!(read::head(&j.db).unwrap(), full);
    };
    check(&j);
    for i in 1..=3 {
        let turn = TurnId(i);
        let start = Entry::TurnStarted {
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
            covered_through: Seq(0),
            summary: "summary".into(),
            pinned: Vec::new(),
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
            j.commit(CommitPlan {
                expected_rev: j.head().unwrap().rev,
                entries,
            })
            .unwrap();
            check(&j);
        }
    }
}
