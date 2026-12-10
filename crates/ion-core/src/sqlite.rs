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

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::journal::{Prepared, input_hash, prepare, storage};
use crate::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, JournalError, JournalHead,
    KeyReceipt, Record, RequestKey, Seq, SessionId,
};

pub use read::{ForkCut, Lineage, ReopenState, SessionHeader, SqliteHistory};

impl SqliteHistory {
    /// Bounded, cancellable substring search over the detached snapshot.
    pub fn search(&self, q: &SearchQuery<'_>) -> Result<SearchPage, JournalError> {
        search::run(self, q)
    }
}

const FORMAT: i64 = 4;
const LINEAGE_FORMAT: i64 = 3;
const LEGACY_FORMAT: i64 = 2;
const FORK_PENDING: i64 = 0;
const SCHEMA: &str = "
    CREATE TABLE meta (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        session_id TEXT NOT NULL,
        format_version INTEGER NOT NULL,
        last_turn INTEGER NOT NULL DEFAULT 0,
        last_activity_ms INTEGER,
        root_workspace TEXT
    );
    CREATE TABLE fork_origin (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        parent_session_id TEXT NOT NULL,
        root_session_id TEXT NOT NULL,
        parent_revision INTEGER NOT NULL,
        digest BLOB NOT NULL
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
        Self::create(lease, session, true, FORMAT, None)
    }

    pub fn open_or_create(
        path: impl AsRef<Path>,
        session: SessionId,
    ) -> Result<Self, JournalError> {
        Self::open_or_create_inner(path.as_ref(), session, None, |_| {})
    }

    /// Visits records during verification. Discard derived state on failure.
    pub fn open_or_create_visit(
        path: impl AsRef<Path>,
        session: SessionId,
        workspace: Option<&str>,
        visit: impl FnMut(Record),
    ) -> Result<Self, JournalError> {
        Self::open_or_create_inner(path.as_ref(), session, workspace, visit)
    }

    fn open_or_create_inner(
        path: &Path,
        session: SessionId,
        workspace: Option<&str>,
        visit: impl FnMut(Record),
    ) -> Result<Self, JournalError> {
        let (lease, created) = Lease::open(new_path(path)?, permissions::Open::Either)?;
        if created || fs::metadata(lease.path()).map_err(storage)?.len() == 0 {
            Self::create(lease, session, created, FORMAT, workspace)
        } else {
            Self::reopen(lease, visit)
        }
    }

    fn create(
        lease: Lease,
        session: SessionId,
        created: bool,
        format: i64,
        workspace: Option<&str>,
    ) -> Result<Self, JournalError> {
        match ensure_empty_sidecars(lease.path())
            .and_then(|()| Self::persistent(&lease, Some((&session, format, workspace))))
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

    /// Visits records during verification. Discard derived state on failure.
    pub fn open_existing_visit(
        path: impl AsRef<Path>,
        visit: impl FnMut(Record),
    ) -> Result<Self, JournalError> {
        let (lease, _) = Lease::open(new_path(path.as_ref())?, permissions::Open::Existing)?;
        Self::reopen(lease, visit)
    }

    /// Copies an identified settled prefix. Historical inputs retain their
    /// keys in the transcript, but only new admissions own live receipts.
    pub fn fork_journal(
        src: &Path,
        dst: &Path,
        session: SessionId,
        cut: &ForkCut,
    ) -> Result<JournalHead, JournalError> {
        let through = cut.through;
        if session == cut.session || session == cut.root {
            return Err(storage("fork requires a new session identity"));
        }
        if !src.is_file() {
            return Err(JournalError::InvalidTransition(format!(
                "fork source not found: {}",
                src.display()
            )));
        }
        let dst = new_path(dst)?;
        let (lease, _) = Lease::open(dst.clone(), permissions::Open::New)?;
        // A crash before the copy commits must not publish an empty session.
        let mut dest = Self::create(lease, session.clone(), true, FORK_PENDING, None)?;
        let mut publishing = false;
        let copied = (|| -> Result<JournalHead, JournalError> {
            // NOFOLLOW rejects paths with symlinked parents (e.g. macOS /var).
            let src = fs::canonicalize(src).map_err(storage)?;
            let src = src
                .to_str()
                .ok_or_else(|| storage("non-UTF8 fork source"))?;
            dest.db
                .execute("ATTACH DATABASE ?1 AS fork_src", [src])
                .map_err(sqlite)?;
            let tx = dest.db.transaction().map_err(sqlite)?;
            let (source, format): (String, i64) = tx
                .query_row(
                    "SELECT session_id, format_version FROM fork_src.meta WHERE id = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(sqlite)?;
            let root = match format {
                LEGACY_FORMAT => source.clone(),
                FORMAT | LINEAGE_FORMAT => tx
                    .query_row(
                        "SELECT root_session_id FROM fork_src.fork_origin WHERE id = 1",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(sqlite)?
                    .unwrap_or_else(|| source.clone()),
                _ => return Err(storage("unsupported fork source format")),
            };
            let workspace = read::root_workspace(&tx, format, true)?;
            if source != cut.session.0 || root != cut.root.0 || workspace != cut.root_workspace {
                return Err(storage("fork source identity or workspace changed"));
            }
            tx.execute(
                "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body) \
                 SELECT seq, kind, turn, NULL, NULL, body FROM fork_src.entries WHERE seq <= ?1",
                params![int(through.0)?],
            )
            .map_err(sqlite)?;
            let mut head = JournalHead::empty(session.clone());
            let mut copied = std::collections::HashSet::new();
            read::visit_records(&tx, |rec| {
                crate::journal::apply_entry(&mut head, &rec, |seq| read::boundary(&tx, seq))?;
                let span = match &rec.entry {
                    Entry::ToolResult {
                        artifact: Some(span),
                        ..
                    }
                    | Entry::ChildToolObserved {
                        artifact: Some(span),
                        ..
                    } => span,
                    _ => return Ok(()),
                };
                if copied.insert(span.id.clone()) {
                    tx.execute(
                        "INSERT INTO artifacts (id, bytes, sha256, complete) \
                         SELECT id, bytes, sha256, complete FROM fork_src.artifacts WHERE id = ?1",
                        [&span.id.0],
                    )
                    .map_err(sqlite)?;
                    tx.execute(
                        "INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) \
                         SELECT artifact_id, chunk_idx, data FROM fork_src.artifact_chunks WHERE artifact_id = ?1",
                        [&span.id.0],
                    )
                    .map_err(sqlite)?;
                    artifact::verify(&tx, span)?;
                }
                if artifact::metadata(&tx, &span.id)?.as_ref() != Some(span) {
                    return Err(storage("fork references a missing or mismatched artifact"));
                }
                Ok(())
            })?;
            crate::journal::validate_cut(&head)?;
            if head.rev != through || head.active.is_some() {
                return Err(JournalError::InvalidTransition(format!(
                    "fork cut at {through:?} is not a settled boundary (rev {:?}, active {:?})",
                    head.rev,
                    head.active.as_ref().map(|a| a.turn)
                )));
            }
            if read::prefix_digest(&tx, through)? != cut.digest {
                return Err(storage("fork source prefix changed"));
            }
            tx.execute(
                "INSERT INTO fork_origin (id, parent_session_id, root_session_id, parent_revision, digest)
                 VALUES (1, ?1, ?2, ?3, ?4)",
                params![cut.session.0, cut.root.0, int(through.0)?, cut.digest],
            )
            .map_err(sqlite)?;
            // Entries, artifacts, provenance, and publication form one cut.
            tx.execute(
                "UPDATE meta SET last_turn = ?1, last_activity_ms = ?2, format_version = ?3, root_workspace = ?4 WHERE id = 1",
                params![
                    int(head.next_turn.0 - 1)?,
                    head.last_activity_ms.map(|ms| int(ms.0)).transpose()?,
                    FORMAT,
                    workspace
                ],
            )
            .map_err(sqlite)?;
            // Validate the destination while publication can still roll back.
            let verified = read::verified_cut(&tx, |_| {})?;
            publishing = true;
            finish(&mut dest.fenced, tx.commit())?;
            dest.db
                .execute_batch("DETACH DATABASE fork_src")
                .map_err(sqlite)?;
            dest.writable()?;
            Ok(verified)
        })();
        // After a publication attempt, preserve the journal for inspection.
        // A lost acknowledgment is not evidence that the commit failed.
        if copied.is_err() && !publishing && dest.writable().is_ok() {
            // Never unlink a replacement path after relinquishing the lease.
            let _ = fs::remove_file(&dst);
        }
        copied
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
        Self::init(&mut db, &session, FORMAT, None)?;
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

    fn persistent(
        lease: &Lease,
        session: Option<(&SessionId, i64, Option<&str>)>,
    ) -> Result<Connection, JournalError> {
        lease.verify_lease()?;
        let mut db = Connection::open_with_flags(
            lease.path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sqlite)?;
        lease.verify_lease()?;
        permissions::verify_db(&db)?;
        Self::configure(&db)?;
        if let Some((session, format, workspace)) = session {
            Self::init(&mut db, session, format, workspace)?;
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

    fn init(
        db: &mut Connection,
        session: &SessionId,
        format: i64,
        workspace: Option<&str>,
    ) -> Result<(), JournalError> {
        let tx = db.transaction().map_err(sqlite)?;
        tx.execute_batch(SCHEMA).map_err(sqlite)?;
        tx.execute(
            "INSERT INTO meta (id, session_id, format_version, root_workspace) VALUES (1, ?1, ?2, ?3)",
            params![session.0, format, workspace],
        )
        .map_err(sqlite)?;
        tx.commit().map_err(sqlite)
    }

    /// Visit the assistant output and settlement of one completed turn.
    pub fn visit_turn_output(
        &self,
        turn: crate::TurnId,
        visit: impl FnMut(&Record),
    ) -> Result<(), JournalError> {
        self.writable()?;
        read::visit_turn_output(&self.db, turn, visit)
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
