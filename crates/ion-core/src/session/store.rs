//! The Session's SQLite store: prepare a candidate, commit, then publish it.
//! The Store holds derived in-memory projections beside the authoritative journal.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    HistoryProjection, SessionEntry, SessionError, artifacts,
    journal::{self, CommittedAppend, JournalIdentity, PreparedAppend, WorkingJournal},
    projection::ProjectionMode,
};
#[cfg(any(not(target_arch = "wasm32"), test))]
use super::{journal::encode_entry, projection::project};

pub(super) const FORMAT_VERSION: u32 = 19;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Header {
    pub(super) version: u32,
    pub(super) id: uuid::Uuid,
    pub(super) provider_session_id: uuid::Uuid,
    pub(super) cwd: Option<PathBuf>,
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) activity_at: Option<SystemTime>,
}

impl Header {
    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(super) fn new(id: uuid::Uuid, cwd: Option<&std::path::Path>) -> Result<Self, SessionError> {
        let cwd = cwd.map(std::path::Path::canonicalize).transpose()?;
        if cwd.as_ref().is_some_and(|cwd| !cwd.is_dir()) {
            return Err(SessionError::InvalidWorkingDirectory);
        }
        Ok(Self {
            version: FORMAT_VERSION,
            // Random prefixes remain useful as catalog selectors and short UI labels.
            id,
            provider_session_id: uuid::Uuid::now_v7(),
            cwd,
            name: None,
            activity_at: None,
        })
    }

    pub(super) fn decode(encoded: &[u8]) -> Result<Self, SessionError> {
        // Reject obsolete formats before interpreting the current payload.
        // Never invent an affinity identity when opening old data.
        #[derive(Deserialize)]
        struct Format {
            version: u32,
        }
        let format: Format = serde_json::from_slice(encoded)?;
        if format.version != FORMAT_VERSION {
            return Err(SessionError::UnsupportedFormat(format.version));
        }
        Ok(serde_json::from_slice(encoded)?)
    }

    /// Session recency is advisory metadata, not a journal timestamp or a
    /// reason to refuse work when a native wall clock has moved backward.
    fn record_activity(&mut self, entries: &[SessionEntry]) -> bool {
        if cfg!(target_arch = "wasm32")
            || !entries.iter().any(|entry| {
                matches!(
                    entry,
                    SessionEntry::TurnStarted { .. }
                        | SessionEntry::Steering { .. }
                        | SessionEntry::Assistant { .. }
                        | SessionEntry::UserShellAdmitted { .. }
                        | SessionEntry::UserShellSettled { .. }
                )
            })
        {
            return false;
        }
        let now = SystemTime::now();
        if now < SystemTime::UNIX_EPOCH || self.activity_at.is_some_and(|previous| previous >= now)
        {
            return false;
        }
        self.activity_at = Some(now);
        true
    }

    pub(super) fn identity(&self) -> JournalIdentity {
        JournalIdentity {
            session: self.id,
            provider_session: self.provider_session_id,
        }
    }
}

/// A checked journal prefix, ready to install in a newly acquired SQLite connection.
/// File creation, leases and WAL policy belong to the connection owner.
#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) struct StoreSeed<'a> {
    entries: &'a [SessionEntry],
    projection: HistoryProjection,
    encoded: Vec<Vec<u8>>,
}

#[cfg(any(not(target_arch = "wasm32"), test))]
impl<'a> StoreSeed<'a> {
    pub fn prepare(entries: &'a [SessionEntry]) -> Result<Self, SessionError> {
        let projection = project(entries.iter().map(Ok), ProjectionMode::Working, &|entry| {
            Ok(entries[(entry - 1) as usize].clone())
        })?;
        let encoded = entries.iter().map(encode_entry).collect::<Result<_, _>>()?;
        Ok(Self {
            entries,
            projection,
            encoded,
        })
    }

    pub fn initialize_in_memory(
        self,
        header: &mut Header,
        install_artifacts: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), SessionError>,
    ) -> Result<Store, SessionError> {
        let connection = Connection::open_in_memory()?;
        configure_connection(&connection)?;
        // Keep SQLite's transient tables and indexes in memory as well.
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        let mut store = self.initialize(connection, header, install_artifacts)?;
        let cost = artifacts::retained_cost(&store.connection)?;
        store.volatile_artifact_budget = Some(
            artifacts::MEMORY_CAPTURE_BUDGET
                .checked_sub(cost)
                .ok_or(SessionError::ArtifactStorageFull)?,
        );
        Ok(store)
    }

    pub fn initialize(
        self,
        mut connection: Connection,
        header: &mut Header,
        install_artifacts: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), SessionError>,
    ) -> Result<Store, SessionError> {
        write_transaction(&mut connection, |tx| {
            initialize_schema(tx)?;
            install_artifacts(tx)?;
            for reference in self.entries.iter().flat_map(artifacts::references) {
                artifacts::validate(tx, reference)?;
            }
            header.record_activity(self.entries);
            tx.execute(
                "INSERT INTO session(id, header) VALUES (1, ?1)",
                params![serde_json::to_vec(header)?],
            )?;
            for body in self.encoded {
                tx.execute("INSERT INTO entries(body) VALUES (?1)", params![body])?;
            }
            Ok(())
        })?;
        Ok(Store::from_projection(
            connection,
            header.identity(),
            self.projection,
        ))
    }
}

pub(super) struct Store {
    pub(super) connection: Connection,
    faulted: bool,
    pub(super) working: WorkingJournal,
    volatile_artifact_budget: Option<usize>,
}

impl Store {
    /// Rebuild from one pinned read of an already acquired, configured connection.
    /// This neither acquires ownership nor repairs unfinished work.
    #[cfg(any(unix, test))]
    pub(super) fn reopen(
        connection: Connection,
        verify: impl FnOnce(&ReadCheckpoint<'_>) -> Result<HistoryProjection, SessionError>,
    ) -> Result<(Self, Header), SessionError> {
        let (header, projection) = {
            let checkpoint = ReadCheckpoint::pin(&connection)?;
            let projection = verify(&checkpoint)?;
            (checkpoint.header, projection)
        };
        Ok((
            Self::from_projection(connection, header.identity(), projection),
            header,
        ))
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    fn from_projection(
        connection: Connection,
        identity: JournalIdentity,
        projection: HistoryProjection,
    ) -> Self {
        Self {
            connection,
            faulted: false,
            working: WorkingJournal::open(identity, projection),
            volatile_artifact_budget: None,
        }
    }

    pub(super) fn ensure_healthy(&self) -> Result<(), SessionError> {
        if self.faulted {
            Err(SessionError::StoreFaulted)
        } else {
            Ok(())
        }
    }

    /// Once a transaction begins, a failed statement is known uncommitted only
    /// after an explicitly successful rollback. COMMIT errors remain uncertain.
    pub(super) fn transaction<T>(
        &mut self,
        write: impl FnOnce(&rusqlite::Transaction<'_>, Header) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let identity = self.working.identity();
        self.transaction_with_header(|tx, header| {
            identity.verify(header.identity())?;
            write(tx, header)
        })
    }

    pub(super) fn artifact_transaction<T>(
        &mut self,
        cost: usize,
        write: impl FnOnce(&rusqlite::Transaction<'_>, Header) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let remaining = self
            .volatile_artifact_budget
            .map(|remaining| {
                remaining
                    .checked_sub(cost)
                    .ok_or(SessionError::ArtifactStorageFull)
            })
            .transpose()?;
        let result = self.transaction(write)?;
        self.volatile_artifact_budget = remaining;
        Ok(result)
    }

    fn transaction_with_header<T>(
        &mut self,
        write: impl FnOnce(&rusqlite::Transaction<'_>, Header) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.ensure_healthy()?;
        // Acquire write authority before sampling identity or tail. Upgrading a
        // deferred read transaction could fail immediately on a busy writer.
        let result = write_transaction_with(
            &mut self.connection,
            rusqlite::TransactionBehavior::Immediate,
            |tx| write(tx, read_header(tx)?),
        );
        if result.as_ref().is_err_and(|error| {
            error.is_commit_uncertain()
                || matches!(
                    error,
                    SessionError::JournalIdentityChanged
                        | SessionError::JournalFrontierChanged { .. }
                )
        }) {
            // A definite mismatch means no write occurred, but this owner can
            // no longer vouch for the projection from which it would prepare one.
            self.faulted = true;
        }
        result
    }

    pub(super) fn commit_turn_change<C: super::turn_write::TurnChange>(
        &mut self,
        change: C,
    ) -> Result<C::Receipt, SessionError> {
        if !change.entries().is_empty() {
            self.append(change.entries())?;
        }
        Ok(change.committed(self.working.state.sequence))
    }

    pub(super) fn append(&mut self, entries: &[SessionEntry]) -> Result<(), SessionError> {
        self.ensure_healthy()?;
        let prepared = self.working.prepare(
            entries,
            |entry| read_entry(&self.connection, entry),
            |reference| artifacts::validate(&self.connection, reference),
        )?;
        let committed = self.commit_append(prepared, entries)?;
        self.working.publish(committed);
        Ok(())
    }

    fn commit_append<'a>(
        &mut self,
        prepared: PreparedAppend<'a>,
        entries: &[SessionEntry],
    ) -> Result<CommittedAppend<'a>, SessionError> {
        let staged = self.transaction_with_header(|tx, mut header| {
            let tail = tx.query_row("SELECT MAX(seq) FROM entries", [], |row| row.get(0))?;
            let mut insert = tx.prepare("INSERT INTO entries(seq, body) VALUES (?1, ?2)")?;
            let staged = prepared.stage(header.identity(), tail, |sequence, body| {
                insert.execute(params![sequence, body])?;
                Ok(())
            })?;
            if header.record_activity(entries) {
                update_header(tx, &header)?;
            }
            Ok(staged)
        })?;
        Ok(staged.acknowledge())
    }
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn write_transaction<T>(
    connection: &mut Connection,
    write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    write_transaction_with(connection, rusqlite::TransactionBehavior::Deferred, write)
}

fn write_transaction_with<T>(
    connection: &mut Connection,
    behavior: rusqlite::TransactionBehavior,
    write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    let tx = connection.transaction_with_behavior(behavior)?;
    match write(&tx) {
        Ok(value) => {
            tx.commit().map_err(|error| SessionError::CommitUncertain {
                error: Box::new(error.into()),
                rollback_error: None,
            })?;
            Ok(value)
        }
        Err(error) => match tx.rollback() {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(SessionError::CommitUncertain {
                error: Box::new(error),
                rollback_error: Some(rollback_error),
            }),
        },
    }
}

/// The SQLite read transaction owns the cut from the header SELECT through
/// replay and any point reads needed to materialize the working context.
pub(super) struct ReadCheckpoint<'a> {
    snapshot: rusqlite::Transaction<'a>,
    pub header: Header,
}

impl<'a> ReadCheckpoint<'a> {
    pub fn pin(connection: &'a Connection) -> Result<Self, SessionError> {
        let snapshot = connection.unchecked_transaction()?;
        let header = read_header(&snapshot)?;
        Ok(Self { snapshot, header })
    }

    pub fn project(
        &self,
        mode: ProjectionMode,
        observe: impl FnMut(SessionEntry),
    ) -> Result<HistoryProjection, SessionError> {
        self.project_until(mode, observe, None)
    }

    pub fn project_until(
        &self,
        mode: ProjectionMode,
        observe: impl FnMut(SessionEntry),
        stop: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<HistoryProjection, SessionError> {
        check_inspection_stop(stop)?;
        let mut statement = self.snapshot.prepare(SCAN_ENTRIES)?;
        let projection = journal::replay(
            SqliteRows(statement.query([])?, stop),
            mode,
            |entry| {
                check_inspection_stop(stop)?;
                read_entry(&self.snapshot, entry)
            },
            observe,
        )?;
        check_inspection_stop(stop)?;
        Ok(projection)
    }
}

const SCAN_ENTRIES: &str = "SELECT seq, body FROM entries ORDER BY seq";

pub(super) fn check_inspection_stop(
    stop: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), SessionError> {
    if stop.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(SessionError::InspectionCancelled);
    }
    Ok(())
}

struct SqliteRows<'a>(
    rusqlite::Rows<'a>,
    Option<&'a tokio_util::sync::CancellationToken>,
);

impl journal::EntryRows for SqliteRows<'_> {
    fn next_record(&mut self) -> Result<Option<journal::EncodedRecord<'_>>, SessionError> {
        check_inspection_stop(self.1)?;
        self.0.next()?.map(encoded_record).transpose()
    }
}

pub(super) fn read_entries(connection: &Connection) -> Result<Vec<SessionEntry>, SessionError> {
    let mut statement = connection.prepare(SCAN_ENTRIES)?;
    journal::decode_rows(SqliteRows(statement.query([])?, None)).collect()
}

pub(super) fn read_entries_through(
    connection: &Connection,
    through: u64,
) -> Result<Vec<SessionEntry>, SessionError> {
    let end = i64::try_from(through).map_err(|_| SessionError::InvalidHistory)?;
    let mut statement =
        connection.prepare("SELECT seq, body FROM entries WHERE seq <= ?1 ORDER BY seq")?;
    let entries = journal::decode_rows(SqliteRows(statement.query([end])?, None))
        .collect::<Result<Vec<_>, _>>()?;
    if entries.len() as u64 != through {
        return Err(SessionError::InvalidHistory);
    }
    Ok(entries)
}

const PAGE_ROWS: i64 = 128;
const PAGE_BYTES: usize = 256 * 1024;

/// Owned encoded rows from one checked SQLite cut. They can be decoded after
/// the snapshot or Store guard is dropped.
pub(super) struct EncodedPage {
    after: u64,
    rows: Vec<(i64, Vec<u8>)>,
}

impl EncodedPage {
    pub(super) fn decode(self) -> Result<Vec<SessionEntry>, SessionError> {
        let mut expected = self.after;
        self.rows
            .into_iter()
            .map(|(sequence, body)| {
                expected = expected
                    .checked_add(1)
                    .ok_or(SessionError::InvalidHistory)?;
                journal::EncodedRecord {
                    sequence,
                    body: &body,
                }
                .decode(expected)
            })
            .collect()
    }
}

/// The caller holds one read snapshot or the pathless Store lock throughout.
pub(super) fn read_encoded_page(
    connection: &Connection,
    after: u64,
    through: u64,
) -> Result<EncodedPage, SessionError> {
    let start = i64::try_from(after).map_err(|_| SessionError::InvalidHistory)?;
    let through = i64::try_from(through).map_err(|_| SessionError::InvalidHistory)?;
    if start > through {
        return Err(SessionError::InvalidHistory);
    }
    check_entry_anchor(connection, start)?;
    if through != start {
        check_entry_anchor(connection, through)?;
    }
    let mut page = EncodedPage {
        after,
        rows: Vec::new(),
    };
    if start == through {
        return Ok(page);
    }

    // SQLite can get a BLOB's length from its record header. Admit rows by
    // length before selecting any bodies, so even the row that stops this
    // page (or a corrupt oversized record) need not load its payload.
    let end = {
        let mut statement = connection.prepare(
            "SELECT seq, CASE WHEN typeof(body) = 'blob' THEN length(body) END
             FROM entries WHERE seq > ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3",
        )?;
        let mut rows = statement.query(params![start, through, PAGE_ROWS])?;
        let mut end = start;
        let mut bytes = 0;
        for _ in 0..PAGE_ROWS {
            let next = end.checked_add(1).ok_or(SessionError::InvalidHistory)?;
            let row = rows.next()?.ok_or(SessionError::InvalidHistory)?;
            if row.get::<_, i64>(0)? != next {
                return Err(SessionError::InvalidHistory);
            }
            let size = row
                .get::<_, Option<i64>>(1)?
                .ok_or(SessionError::InvalidHistory)?;
            let size = usize::try_from(size).map_err(|_| SessionError::InvalidHistory)?;
            if end != start && size > PAGE_BYTES - bytes {
                break;
            }
            if size > journal::MAX_ENTRY_BYTES {
                return Err(SessionError::EntryTooLarge);
            }
            end = next;
            bytes += size;
            if bytes >= PAGE_BYTES || end == through {
                break;
            }
        }
        end
    };

    let mut statement = connection
        .prepare("SELECT seq, body FROM entries WHERE seq > ?1 AND seq <= ?2 ORDER BY seq")?;
    let mut rows = statement.query(params![start, end])?;
    while let Some(row) = rows.next()? {
        let record = encoded_record(row)?;
        page.rows.push((record.sequence, record.body.to_vec()));
    }
    Ok(page)
}

fn check_entry_anchor(connection: &Connection, seq: i64) -> Result<(), SessionError> {
    if seq != 0
        && !connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE seq = ?1)",
            [seq],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(SessionError::InvalidHistory);
    }
    Ok(())
}

pub(super) fn shell_settlement(
    connection: &Connection,
    admission: u64,
    upper: u64,
) -> Result<Option<(u64, usize)>, SessionError> {
    let row: Option<(i64,i64)> = connection.query_row("SELECT seq,length(body) FROM entries WHERE json_extract(body,'$.kind')='user_shell_settled' AND json_extract(body,'$.data.admission_entry')=?1 AND seq<=?2", params![i64::try_from(admission).map_err(|_| SessionError::InvalidHistory)?, i64::try_from(upper).map_err(|_| SessionError::InvalidHistory)?], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
    row.map(|(coordinate, bytes)| {
        Ok((
            u64::try_from(coordinate).map_err(|_| SessionError::InvalidHistory)?,
            usize::try_from(bytes).map_err(|_| SessionError::InvalidHistory)?,
        ))
    })
    .transpose()
}

pub(super) fn read_entry(
    connection: &Connection,
    entry: u64,
) -> Result<SessionEntry, SessionError> {
    let mut statement =
        connection.prepare_cached("SELECT seq, body FROM entries WHERE seq = ?1")?;
    let mut rows = statement.query(params![
        i64::try_from(entry).map_err(|_| SessionError::InvalidContextPoint)?
    ])?;
    let row = rows.next()?.ok_or(SessionError::InvalidHistory)?;
    encoded_record(row)?.decode(entry)
}

fn encoded_record<'row>(
    row: &'row rusqlite::Row<'_>,
) -> Result<journal::EncodedRecord<'row>, SessionError> {
    Ok(journal::EncodedRecord {
        sequence: row.get(0)?,
        body: row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| SessionError::InvalidHistory)?,
    })
}

pub(super) fn check_read_frontier(
    snapshot: &Connection,
    expected: u64,
) -> Result<(), SessionError> {
    // Separate scalar subqueries let SQLite seek either end. A row at
    // zero is not an empty journal.
    let (first, last): (Option<i64>, Option<i64>) = snapshot.query_row(
        "SELECT (SELECT MIN(seq) FROM entries), (SELECT MAX(seq) FROM entries)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let revision = match (first, last) {
        (None, None) => 0,
        (Some(1), Some(last)) if last > 0 => last as u64,
        _ => return Err(SessionError::InvalidHistory),
    };
    if revision != expected {
        return Err(SessionError::InvalidHistory);
    }
    Ok(())
}

pub(super) fn read_header(connection: &Connection) -> Result<Header, SessionError> {
    let encoded: Vec<u8> = connection
        .query_row("SELECT header FROM session WHERE id=1", [], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or(SessionError::InvalidDatabase)?;
    Header::decode(&encoded)
}

pub(super) fn update_header(connection: &Connection, header: &Header) -> Result<(), SessionError> {
    connection.execute(
        "UPDATE session SET header = ?1 WHERE id = 1",
        params![serde_json::to_vec(header)?],
    )?;
    Ok(())
}

pub(super) fn configure_connection(connection: &Connection) -> Result<(), SessionError> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn initialize_schema(connection: &Connection) -> Result<(), SessionError> {
    connection.execute_batch("CREATE TABLE session (id INTEGER PRIMARY KEY CHECK(id=1), header BLOB NOT NULL); CREATE TABLE entries (seq INTEGER PRIMARY KEY, body BLOB NOT NULL);
CREATE UNIQUE INDEX request_keys ON entries(json_extract(body, '$.data.request.scope'), json_extract(body, '$.data.request.id')) WHERE json_extract(body, '$.kind') = 'turn_started' AND json_extract(body, '$.data.request') IS NOT NULL;
CREATE UNIQUE INDEX delegation_runs ON entries(json_extract(body, '$.data.record.run')) WHERE json_extract(body, '$.kind') = 'delegation_admitted';
CREATE UNIQUE INDEX delegation_created_children ON entries(json_extract(body, '$.data.record.child')) WHERE json_extract(body, '$.kind') = 'delegation_admitted' AND json_extract(body, '$.data.record.spec.target.type') IN ('fresh', 'fork');
CREATE UNIQUE INDEX child_bindings ON entries(json_extract(body, '$.data.record.run')) WHERE json_extract(body, '$.kind') = 'child_session_of';
CREATE INDEX turn_ends ON entries(json_extract(body, '$.data.turn')) WHERE json_extract(body, '$.kind') = 'turn_ended';
CREATE UNIQUE INDEX shell_results ON entries(json_extract(body,'$.data.admission_entry')) WHERE json_extract(body,'$.kind')='user_shell_settled';")?;
    super::artifacts::initialize(connection)?;
    Ok(())
}
