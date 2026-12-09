mod artifact;
mod permissions;
mod read;
mod search;

use permissions::Lease;
pub use permissions::{create_private_dir, create_private_dir_all};
pub use search::{PAGE_BUDGET, SearchPage, SearchQuery};
#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::journal::{Prepared, input_hash, prepare, storage};
use crate::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, JournalError, JournalHead,
    KeyReceipt, Record, RequestKey, Seq, SessionId,
};

pub use read::{ReopenState, SessionHeader, SqliteHistory};

impl SqliteHistory {
    /// Bounded, cancellable substring search over the detached snapshot.
    pub fn search(&self, q: &SearchQuery<'_>) -> Result<SearchPage, JournalError> {
        search::run(self, q)
    }
}

const FORMAT: i64 = 2;
const SCHEMA: &str = "
    CREATE TABLE meta (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        session_id TEXT NOT NULL,
        format_version INTEGER NOT NULL,
        last_turn INTEGER NOT NULL DEFAULT 0,
        last_activity_ms INTEGER
    );
    CREATE TABLE entries (
        seq INTEGER PRIMARY KEY,
        kind TEXT NOT NULL,
        turn INTEGER,
        req_key TEXT UNIQUE,
        input_hash BLOB,
        body BLOB NOT NULL
    );
    CREATE INDEX entries_turn_kind ON entries(turn, kind);
    CREATE TABLE artifacts (
        id TEXT PRIMARY KEY,
        bytes INTEGER NOT NULL,
        sha256 BLOB NOT NULL,
        complete INTEGER NOT NULL
    );
    CREATE TABLE artifact_chunks (
        artifact_id TEXT NOT NULL REFERENCES artifacts(id),
        chunk_idx INTEGER NOT NULL,
        data BLOB NOT NULL,
        PRIMARY KEY(artifact_id, chunk_idx)
    );
";

pub struct SqliteJournal {
    db: Connection,
    head: JournalHead,
    _lease: Option<Lease>,
    fenced: bool,
    #[cfg(test)]
    lose_ack: bool,
}

impl SqliteJournal {
    pub fn open_new(path: impl AsRef<Path>, session: SessionId) -> Result<Self, JournalError> {
        let path = new_path(path.as_ref())?;
        let (lease, _) = Lease::open(path, permissions::Open::New)?;
        Self::create(lease, session, true)
    }

    pub fn open_or_create(
        path: impl AsRef<Path>,
        session: SessionId,
    ) -> Result<Self, JournalError> {
        Self::open_or_create_inner(path.as_ref(), session, |_| {})
    }

    pub fn open_or_create_with_records(
        path: impl AsRef<Path>,
        session: SessionId,
    ) -> Result<(Self, Vec<Record>), JournalError> {
        let mut records = Vec::new();
        let db = Self::open_or_create_inner(path.as_ref(), session, |rec| records.push(rec))?;
        Ok((db, records))
    }

    fn open_or_create_inner(
        path: &Path,
        session: SessionId,
        visit: impl FnMut(Record),
    ) -> Result<Self, JournalError> {
        let (lease, created) = Lease::open(new_path(path)?, permissions::Open::Either)?;
        if created || fs::metadata(lease.path()).map_err(storage)?.len() == 0 {
            Self::create(lease, session, created)
        } else {
            Self::reopen(lease, visit)
        }
    }

    fn create(lease: Lease, session: SessionId, created: bool) -> Result<Self, JournalError> {
        match ensure_empty_sidecars(lease.path())
            .and_then(|()| Self::persistent(&lease, Some(&session)))
        {
            Ok(db) => Ok(Self::new(db, Some(lease), JournalHead::empty(session))),
            Err(err) if !created || lease.verify_lease().is_err() => Err(err),
            Err(err) => match fs::remove_file(lease.path()) {
                Ok(()) => Err(err),
                Err(cleanup) => Err(storage(format!(
                    "{err}; removing new journal failed: {cleanup}"
                ))),
            },
        }
    }

    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let (lease, _) = Lease::open(new_path(path.as_ref())?, permissions::Open::Existing)?;
        Self::reopen(lease, |_| {})
    }

    pub fn open_existing_with_records(
        path: impl AsRef<Path>,
    ) -> Result<(Self, Vec<Record>), JournalError> {
        let (lease, _) = Lease::open(new_path(path.as_ref())?, permissions::Open::Existing)?;
        let mut records = Vec::new();
        let db = Self::reopen(lease, |rec| records.push(rec))?;
        Ok((db, records))
    }

    /// Copies the settled prefix through `through` into a new journal under
    /// `session`. Entries keep their original seqs, so keyed receipts,
    /// compaction cuts, and artifact references resolve exactly as in the
    /// source. The copy is reopened and folded; any head mismatch (wrong
    /// revision, or a turn still active at the cut) removes the dest file
    /// and fails instead of leaving a half-valid session behind.
    pub fn fork_journal(
        src: &Path,
        dst: &Path,
        session: SessionId,
        through: Seq,
    ) -> Result<JournalHead, JournalError> {
        if !src.is_file() {
            return Err(JournalError::InvalidTransition(format!(
                "fork source not found: {}",
                src.display()
            )));
        }
        let mut dest = Self::open_new(dst, session.clone())?;
        let copied = (|| -> Result<(), JournalError> {
            // Canonicalize: the dest connection is NOFOLLOW, and temp dirs
            // under symlinked parents (macOS /var) would refuse the attach.
            let src_literal = fs::canonicalize(src)
                .map_err(|e| storage(format!("fork source: {e}")))?
                .to_string_lossy()
                .replace('\'', "''");
            dest.db
                .execute_batch(&format!("ATTACH DATABASE '{src_literal}' AS fork_src"))
                .map_err(|e| storage(format!("attach fork source: {e}")))?;
            let tx = dest
                .db
                .transaction()
                .map_err(|e| storage(format!("fork begin: {e}")))?;
            tx.execute(
                "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body) \
                 SELECT seq, kind, turn, req_key, input_hash, body FROM fork_src.entries WHERE seq <= ?1",
                params![through.0 as i64],
            ).map_err(|e| storage(format!("fork entries: {e}")))?;
            tx.execute(
                "INSERT INTO artifacts (id, bytes, sha256, complete) \
                 SELECT id, bytes, sha256, complete FROM fork_src.artifacts",
                [],
            )
            .map_err(|e| storage(format!("fork artifacts: {e}")))?;
            tx.execute(
                "INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) \
                 SELECT artifact_id, chunk_idx, data FROM fork_src.artifact_chunks",
                [],
            )
            .map_err(|e| storage(format!("fork chunks: {e}")))?;
            tx.commit()
                .map_err(|e| storage(format!("fork commit: {e}")))?;
            dest.db
                .execute_batch("DETACH DATABASE fork_src")
                .map_err(|e| storage(format!("fork detach: {e}")))?;
            Ok(())
        })();
        if let Err(err) = copied {
            drop(dest);
            let _ = fs::remove_file(dst);
            return Err(err);
        }
        // Dest meta must match the fold of exactly the copied entries
        // (last_turn and last-activity are re-verified on reopen). Every
        // failure past the copy removes the dest: no half-valid session.
        let dst_path = dst.to_path_buf();
        let fork_session = session.clone();
        let verified = move || -> Result<JournalHead, JournalError> {
            let history = SqliteHistory::open(&dst_path)?;
            let mut records = Vec::new();
            let mut after = Seq(0);
            loop {
                let page = history.page(after, 512)?;
                if page.is_empty() {
                    break;
                }
                let Some(last) = page.last() else { break };
                after = last.seq;
                records.extend(page);
            }
            let folded = crate::fold_head(fork_session, &records)?;
            dest.db
                .execute(
                    "UPDATE meta SET last_turn = ?1, last_activity_ms = ?2 WHERE id = 1",
                    params![
                        folded.next_turn.0.saturating_sub(1) as i64,
                        folded.last_activity_ms.map(|w| w.0 as i64)
                    ],
                )
                .map_err(storage)?;
            drop(dest);
            Self::open_existing(&dst_path)?.head()
        }();
        let head = match verified {
            Ok(head) => head,
            Err(err) => {
                let _ = fs::remove_file(dst);
                return Err(err);
            }
        };
        if head.session != session || head.rev != through || head.active.is_some() {
            let _ = fs::remove_file(dst);
            return Err(JournalError::InvalidTransition(format!(
                "fork cut at {through:?} is not a settled boundary (rev {:?}, active {:?})",
                head.rev,
                head.active.as_ref().map(|a| a.turn)
            )));
        }
        Ok(head)
    }

    fn reopen(lease: Lease, visit: impl FnMut(Record)) -> Result<Self, JournalError> {
        let db = Self::persistent(&lease, None)?;
        let head = read::verified_head(&db, visit)?;
        lease.verify_lease()?;
        permissions::verify_db(&db)?;
        Ok(Self::new(db, Some(lease), head))
    }

    pub fn in_memory(session: SessionId) -> Result<Self, JournalError> {
        let mut db = Connection::open_in_memory().map_err(sqlite)?;
        Self::configure(&db)?;
        Self::init(&mut db, &session)?;
        Ok(Self::new(db, None, JournalHead::empty(session)))
    }

    fn new(db: Connection, lease: Option<Lease>, head: JournalHead) -> Self {
        Self {
            db,
            head,
            _lease: lease,
            fenced: false,
            #[cfg(test)]
            lose_ack: false,
        }
    }

    fn persistent(lease: &Lease, session: Option<&SessionId>) -> Result<Connection, JournalError> {
        lease.verify_lease()?;
        let mut db = Connection::open_with_flags(
            lease.path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sqlite)?;
        lease.verify_lease()?;
        permissions::verify_db(&db)?;
        Self::configure(&db)?;
        if let Some(session) = session {
            Self::init(&mut db, session)?;
        } else {
            read::session(&db)?;
        }
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(sqlite)?;
        let mode: String = db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(sqlite)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(storage("SQLite did not enable WAL"));
        }
        lease.verify_lease()?;
        permissions::verify_db(&db)?;
        Ok(db)
    }

    fn configure(db: &Connection) -> Result<(), JournalError> {
        db.busy_timeout(Duration::from_secs(5)).map_err(sqlite)?;
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(sqlite)?;
        db.pragma_update(None, "foreign_keys", true).map_err(sqlite)
    }

    fn init(db: &mut Connection, session: &SessionId) -> Result<(), JournalError> {
        let tx = db.transaction().map_err(sqlite)?;
        tx.execute_batch(SCHEMA).map_err(sqlite)?;
        tx.execute(
            "INSERT INTO meta (id, session_id, format_version) VALUES (1, ?1, ?2)",
            params![session.0, FORMAT],
        )
        .map_err(sqlite)?;
        tx.commit().map_err(sqlite)
    }

    pub fn reopen_state(&self) -> Result<ReopenState, JournalError> {
        self.writable()?;
        read::reopen_state(&self.db, self.head.clone())
    }

    pub fn write_artifact(
        &mut self,
        id: ArtifactId,
        bytes: &[u8],
        complete: bool,
    ) -> Result<ArtifactRef, JournalError> {
        self.write_artifact_reader(id, bytes, complete)
    }

    pub fn write_artifact_reader(
        &mut self,
        id: ArtifactId,
        reader: impl std::io::Read,
        complete: bool,
    ) -> Result<ArtifactRef, JournalError> {
        self.seal_artifact(id, reader, complete, None)
    }

    pub fn seal_artifact(
        &mut self,
        id: ArtifactId,
        reader: impl std::io::Read,
        complete: bool,
        promised: Option<u64>,
    ) -> Result<ArtifactRef, JournalError> {
        self.writable()?;
        let staged = artifact::stage(id, reader, complete, promised)?;
        self.writable()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite)?;
        let span = artifact::write(&tx, staged)?;
        finish(&mut self.fenced, tx.commit())?;
        Ok(span)
    }

    fn writable(&self) -> Result<(), JournalError> {
        if self.fenced
            || self._lease.as_ref().is_some_and(|lease| {
                lease.verify_lease().is_err() || permissions::verify_db(&self.db).is_err()
            })
        {
            Err(JournalError::Fenced)
        } else {
            Ok(())
        }
    }
}

impl Journal for SqliteJournal {
    fn head(&self) -> Result<JournalHead, JournalError> {
        self.writable()?;
        Ok(self.head.clone())
    }

    fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError> {
        self.writable()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite)?;
        let (head, records) = match prepare(
            &self.head,
            plan,
            |key| read::lookup_key(&tx, key),
            |seq| read::boundary(&tx, seq),
        )? {
            Prepared::Apply { head, records } => (head, records),
            Prepared::Existing(old) => return Ok(CommitOutcome::Existing(old)),
        };
        for rec in &records {
            insert(&tx, rec)?;
        }
        if self.head.last_activity_ms != head.last_activity_ms
            || self.head.next_turn != head.next_turn
        {
            tx.execute(
                "UPDATE meta SET last_turn = ?1, last_activity_ms = ?2 WHERE id = 1",
                params![
                    int(head.next_turn.0 - 1)?,
                    head.last_activity_ms.map(|ms| int(ms.0)).transpose()?
                ],
            )
            .map_err(sqlite)?;
        }
        let ack = tx.commit();
        #[cfg(test)]
        let ack = if std::mem::take(&mut self.lose_ack) {
            ack.and(Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                Some("simulated lost acknowledgment".into()),
            )))
        } else {
            ack
        };
        finish(&mut self.fenced, ack)?;
        self.head = head;
        Ok(CommitOutcome::Applied(self.head.rev))
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        read::lookup_key(&self.db, key)
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        read::page(&self.db, after, limit)
    }
}

fn insert(db: &Connection, rec: &Record) -> Result<(), JournalError> {
    if let Entry::ToolResult {
        artifact: Some(span),
        ..
    }
    | Entry::ChildToolObserved {
        artifact: Some(span),
        ..
    } = &rec.entry
        && artifact::metadata(db, &span.id)?.as_ref() != Some(span)
    {
        return Err(storage("tool result references an unsealed artifact"));
    }
    let (key, hash) = rec
        .entry
        .admission()
        .map_or((None, None), |(key, kind, input, _)| {
            (Some(&key.0), Some(input_hash(kind, input)))
        });
    let kind = rec.entry.kind();
    let body = serde_json::to_vec(&rec.entry).map_err(storage)?;
    let n = db.execute(
        "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![int(rec.seq.0)?, kind, rec.entry.turn().map(|turn| int(turn.0)).transpose()?, key, hash, body],
    ).map_err(sqlite)?;
    if n != 1 {
        return Err(storage("journal entry insert did not affect one row"));
    }
    Ok(())
}

fn ensure_empty_sidecars(path: &Path) -> Result<(), JournalError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(name) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(storage(err)),
            Ok(_) => return Err(storage("empty journal has SQLite sidecars")),
        }
    }
    Ok(())
}

fn new_path(path: &Path) -> Result<PathBuf, JournalError> {
    let name = path
        .file_name()
        .ok_or_else(|| storage("missing journal filename"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(fs::canonicalize(parent).map_err(storage)?.join(name))
}

fn sqlite(err: rusqlite::Error) -> JournalError {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    if matches!(err.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked)) {
        JournalError::Busy(err.to_string())
    } else {
        storage(err)
    }
}

fn finish(fenced: &mut bool, ack: rusqlite::Result<()>) -> Result<(), JournalError> {
    ack.map_err(|err| {
        if matches!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        ) {
            return sqlite(err);
        }
        *fenced = true;
        JournalError::CommitUncertain(err.to_string())
    })
}

fn int(n: u64) -> Result<i64, JournalError> {
    i64::try_from(n).map_err(storage)
}

fn uint(n: i64) -> Result<u64, JournalError> {
    u64::try_from(n).map_err(storage)
}
