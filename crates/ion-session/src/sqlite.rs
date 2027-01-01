mod artifact;
mod fork;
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

use crate::journal::{PreparedCommit, input_hash, prepare_commit, storage};
use crate::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, DelegationOrigin, Journal, JournalError,
    JournalHead, KeyReceipt, Record, RequestKey, Seq, SessionId,
};

pub use read::{
    ForkCut, Lineage, ReopenCut, ReopenIdentity, ReopenState, SessionHeader, SessionPreview,
    SqliteHistory,
};

const FORMAT: i64 = 261;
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
    CREATE TABLE delegation_origin (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        parent_session_id TEXT NOT NULL,
        parent_seq INTEGER NOT NULL,
        parent_idx INTEGER NOT NULL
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
    CREATE INDEX entries_context ON entries(seq) WHERE kind = 'model_context';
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

/// Detached identity, without a connection or writer lease.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HistoryBinding {
    path: PathBuf,
    session: SessionId,
    #[cfg(unix)]
    inode: permissions::unix::Inode,
}

impl HistoryBinding {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn open(&self) -> Result<SqliteHistory, JournalError> {
        SqliteHistory::open_bound(&self.path, Some(self))
    }
}

impl SqliteJournal {
    pub fn history_binding(&self) -> Option<HistoryBinding> {
        let lease = self._lease.as_ref()?;
        Some(HistoryBinding {
            path: lease.path().to_owned(),
            session: self.head.session.clone(),
            #[cfg(unix)]
            inode: lease.inode(),
        })
    }

    pub fn open_new(path: impl AsRef<Path>, session: SessionId) -> Result<Self, JournalError> {
        Self::open_new_in(path, session, None)
    }

    pub fn open_new_in(
        path: impl AsRef<Path>,
        session: SessionId,
        workspace: Option<&str>,
    ) -> Result<Self, JournalError> {
        let (lease, _) = Lease::open(new_path(path.as_ref())?, permissions::Open::New)?;
        Self::create(lease, session, true, FORMAT, workspace, None)
    }

    pub fn open_new_delegated(
        path: impl AsRef<Path>,
        session: SessionId,
        workspace: Option<&str>,
        delegation: DelegationOrigin,
    ) -> Result<Self, JournalError> {
        if delegation.parent.0.is_empty() || delegation.parent == session {
            return Err(storage(
                "delegation requires a distinct parent session identity",
            ));
        }
        let (lease, _) = Lease::open(new_path(path.as_ref())?, permissions::Open::New)?;
        Self::create(lease, session, true, FORMAT, workspace, Some(&delegation))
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
            Self::create(lease, session, created, FORMAT, workspace, None)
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
        delegation: Option<&DelegationOrigin>,
    ) -> Result<Self, JournalError> {
        match ensure_empty_sidecars(lease.path()).and_then(|()| {
            Self::persistent(&lease, Some((&session, format, workspace, delegation)))
        }) {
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

    fn reopen(lease: Lease, visit: impl FnMut(Record)) -> Result<Self, JournalError> {
        // Even closing a writable connection can checkpoint an existing WAL.
        // Preflight read-only, then recheck on the writer before enabling WAL.
        SqliteHistory::open(lease.path())?;
        let db = Self::persistent(&lease, None)?;
        let head = read::verified_head(&db, visit)?;
        lease.verify_lease()?;
        permissions::verify_db(&db)?;
        Ok(Self::new(db, Some(lease), head))
    }

    pub fn in_memory(session: SessionId) -> Result<Self, JournalError> {
        let mut db = Connection::open_in_memory().map_err(sqlite)?;
        Self::configure(&db)?;
        Self::init(&mut db, &session, FORMAT, None, None)?;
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
        session: Option<(&SessionId, i64, Option<&str>, Option<&DelegationOrigin>)>,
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
        if let Some((session, format, workspace, delegation)) = session {
            Self::init(&mut db, session, format, workspace, delegation)?;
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
        delegation: Option<&DelegationOrigin>,
    ) -> Result<(), JournalError> {
        let tx = db.transaction().map_err(sqlite)?;
        tx.execute_batch(SCHEMA).map_err(sqlite)?;
        tx.execute(
            "INSERT INTO meta (id, session_id, format_version, root_workspace) VALUES (1, ?1, ?2, ?3)",
            params![session.0, format, workspace],
        )
        .map_err(sqlite)?;
        if let Some(d) = delegation {
            Self::record_delegation(&tx, d)?;
        }
        tx.commit().map_err(sqlite)
    }

    fn record_delegation(db: &Connection, d: &DelegationOrigin) -> Result<(), JournalError> {
        db.execute(
            "INSERT INTO delegation_origin (id, parent_session_id, parent_seq, parent_idx)
             VALUES (1, ?1, ?2, ?3)",
            params![
                d.parent.0,
                int(d.occurrence.seq.0)?,
                i64::from(d.occurrence.idx)
            ],
        )
        .map_err(sqlite)?;
        Ok(())
    }

    /// Visit the assistant or operator output and settlement of one completed turn.
    pub fn visit_turn_output(
        &self,
        turn: crate::TurnId,
        visit: impl FnMut(&Record),
    ) -> Result<(), JournalError> {
        self.writable()?;
        read::visit_turn_output(&self.db, turn, visit)
    }

    pub fn name(&self) -> Result<Option<String>, JournalError> {
        self.writable()?;
        read::name(&self.db)
    }

    /// Presentation metadata, independent of the immutable history and fork cut.
    pub fn set_name(&mut self, name: Option<&str>) -> Result<(), JournalError> {
        self.writable()?;
        let name = name.map(str::trim);
        if name.is_some_and(|name| {
            name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control)
        }) {
            return Err(storage("session name must be 1–128 non-control characters"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_name (
                id INTEGER PRIMARY KEY CHECK(id = 1),
                name TEXT NOT NULL
            );",
        )
        .map_err(sqlite)?;
        match name {
            Some(name) => tx.execute(
                "INSERT INTO session_name (id, name) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name",
                params![name],
            ),
            None => tx.execute("DELETE FROM session_name WHERE id = 1", []),
        }
        .map_err(sqlite)?;
        finish(&mut self.fenced, tx.commit())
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
        self.commit_artifact(staged)
    }

    /// Store a tool capture, reusing an existing verified payload when possible.
    /// Small captures use the supplied fresh ID. Always use the returned reference.
    pub fn seal_capture(
        &mut self,
        fresh: ArtifactId,
        reader: impl std::io::Read,
        complete: bool,
        promised: Option<u64>,
    ) -> Result<ArtifactRef, JournalError> {
        self.writable()?;
        let staged = artifact::stage(fresh, reader, complete, promised)?;
        self.commit_artifact(staged.for_capture(&self.head.session))
    }

    fn commit_artifact(&mut self, staged: artifact::Staged) -> Result<ArtifactRef, JournalError> {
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
        let (head, records) = match prepare_commit(
            &self.head,
            plan,
            |key| read::lookup_key(&tx, key),
            |seq| read::boundary(&tx, seq),
        )? {
            PreparedCommit::Apply { head, records } => (head, records),
            PreparedCommit::Existing(old) => return Ok(CommitOutcome::Existing(old)),
        };
        let mut digest = read::tip(&tx, self.head.rev)?;
        for rec in &records {
            digest = insert(&tx, rec, digest)?;
        }
        read::save_tip(&tx, head.rev, digest)?;
        if self.head.last_activity_ms != head.last_activity_ms
            || self.head.next_turn != head.next_turn
        {
            let changed = tx
                .execute(
                    "UPDATE meta SET last_turn = ?1, last_activity_ms = ?2 WHERE id = 1",
                    params![
                        int(head.next_turn.0 - 1)?,
                        head.last_activity_ms.map(|ms| int(ms.0)).transpose()?
                    ],
                )
                .map_err(sqlite)?;
            if changed != 1 {
                return Err(storage("journal metadata update did not affect one row"));
            }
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
        Ok(CommitOutcome::Applied(records))
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        self.writable()?;
        read::lookup_key(&self.db, key)
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        self.writable()?;
        read::page(&self.db, after, limit)
    }
}

fn insert(db: &Connection, rec: &Record, digest: [u8; 32]) -> Result<[u8; 32], JournalError> {
    if let Some(span) = rec.entry.artifact()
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
    let body = encode_entry(&rec.entry)?;
    let n = db.execute(
        "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![int(rec.seq.0)?, kind, rec.entry.turn().map(|turn| int(turn.0)).transpose()?, key, hash, body],
    ).map_err(sqlite)?;
    if n != 1 {
        return Err(storage("journal entry insert did not affect one row"));
    }
    Ok(read::extend(digest, rec.seq, kind, &body))
}

// Bound the actual stored tree, including opaque provider payloads, schemas
// and scratch. Reserve 32 levels for Record and other replay envelopes below
// serde_json's 128-level read limit. Do not build a second copy to check it.
fn encode_entry(entry: &crate::Entry) -> Result<Vec<u8>, JournalError> {
    use serde::Serialize;
    use serde_json::ser::{CompactFormatter, Formatter};
    use std::io::{self, Write};

    struct Bounded(usize);
    impl Bounded {
        fn enter(&mut self) -> io::Result<()> {
            if self.0 >= 96 {
                return Err(io::Error::other(
                    "journal JSON exceeds 96 levels of nesting",
                ));
            }
            self.0 += 1;
            Ok(())
        }
    }
    impl Formatter for Bounded {
        fn begin_array<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
            self.enter()?;
            CompactFormatter.begin_array(w)
        }
        fn end_array<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
            self.0 -= 1;
            CompactFormatter.end_array(w)
        }
        fn begin_object<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
            self.enter()?;
            CompactFormatter.begin_object(w)
        }
        fn end_object<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
            self.0 -= 1;
            CompactFormatter.end_object(w)
        }
    }
    let mut body = Vec::new();
    entry
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut body,
            Bounded(0),
        ))
        .map_err(|err| crate::journal::transition(&err.to_string()))?;
    Ok(body)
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
