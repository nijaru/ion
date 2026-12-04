mod artifact;
mod permissions;
mod read;

use permissions::private_file;
pub use permissions::{create_private_dir, create_private_dir_all};
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::journal::{Prepared, input_hash, prepare, storage};
use crate::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, JournalError, JournalHead,
    KeyReceipt, Record, RequestKey, Seq, SessionId,
};

pub use read::SqliteHistory;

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
    _lease: Option<File>,
    fenced: bool,
    #[cfg(test)]
    lose_ack: bool,
}

impl SqliteJournal {
    pub fn open_new(path: impl AsRef<Path>, session: SessionId) -> Result<Self, JournalError> {
        let path = new_path(path.as_ref())?;
        let lease = lease(&path)?;
        private_file()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(storage)?;
        match Self::persistent(&path, Some(&session)) {
            Ok(db) => Ok(Self::new(db, Some(lease), JournalHead::empty(session))),
            Err(err) => match fs::remove_file(&path) {
                Ok(()) => Err(err),
                Err(cleanup) => Err(storage(format!(
                    "{err}; removing new journal failed: {cleanup}"
                ))),
            },
        }
    }

    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = fs::canonicalize(path).map_err(storage)?;
        reject_hard_links(&path)?;
        let lease = lease(&path)?;
        let db = Self::persistent(&path, None)?;
        let head = read::head(&db)?;
        Ok(Self::new(db, Some(lease), head))
    }

    pub fn in_memory(session: SessionId) -> Result<Self, JournalError> {
        let mut db = Connection::open_in_memory().map_err(storage)?;
        Self::configure(&db)?;
        Self::init(&mut db, &session)?;
        Ok(Self::new(db, None, JournalHead::empty(session)))
    }

    fn new(db: Connection, lease: Option<File>, head: JournalHead) -> Self {
        Self {
            db,
            head,
            _lease: lease,
            fenced: false,
            #[cfg(test)]
            lose_ack: false,
        }
    }

    fn persistent(path: &Path, session: Option<&SessionId>) -> Result<Connection, JournalError> {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(storage)?;
        Self::configure(&db)?;
        if session.is_none() {
            read::session(&db)?;
        }
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(storage)?;
        let mode: String = db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(storage)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(storage("SQLite did not enable WAL"));
        }
        if let Some(session) = session {
            Self::init(&mut db, session)?;
        }
        Ok(db)
    }

    fn configure(db: &Connection) -> Result<(), JournalError> {
        db.busy_timeout(Duration::from_secs(5)).map_err(storage)?;
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(storage)?;
        db.pragma_update(None, "foreign_keys", true)
            .map_err(storage)
    }

    fn init(db: &mut Connection, session: &SessionId) -> Result<(), JournalError> {
        let tx = db.transaction().map_err(storage)?;
        tx.execute_batch(SCHEMA).map_err(storage)?;
        tx.execute(
            "INSERT INTO meta (id, session_id, format_version) VALUES (1, ?1, ?2)",
            params![session.0, FORMAT],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)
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
        self.writable()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let span = artifact::write(&tx, id, reader, complete)?;
        finish(&mut self.fenced, tx.commit())?;
        Ok(span)
    }

    fn writable(&self) -> Result<(), JournalError> {
        if self.fenced {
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
            .map_err(storage)?;
        let (head, records) = match prepare(&self.head, plan, |key| read::lookup_key(&tx, key))? {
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
            .map_err(storage)?;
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
    db.execute(
        "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![int(rec.seq.0)?, kind, rec.entry.turn().map(|turn| int(turn.0)).transpose()?, key, hash, body],
    ).map_err(storage)?;
    Ok(())
}

#[cfg(unix)]
fn reject_hard_links(path: &Path) -> Result<(), JournalError> {
    use std::os::unix::fs::MetadataExt;

    if fs::metadata(path).map_err(storage)?.nlink() > 1 {
        return Err(storage("hard-linked journal database"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn reject_hard_links(_: &Path) -> Result<(), JournalError> {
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

fn lease(path: &Path) -> Result<File, JournalError> {
    let mut sidecar = OsString::from(path.as_os_str());
    sidecar.push(".lock");
    // Keep the inode across writer handoffs so contenders always lock the same file.
    let file = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sidecar)
        .map_err(storage)?;
    file.try_lock().map_err(storage)?;
    Ok(file)
}

fn finish(fenced: &mut bool, ack: rusqlite::Result<()>) -> Result<(), JournalError> {
    ack.map_err(|err| {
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
