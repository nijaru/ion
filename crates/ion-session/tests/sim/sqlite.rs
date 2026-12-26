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
