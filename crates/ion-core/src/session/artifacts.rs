//! Session-owned binary captures. Chunk commits never span external work.
//! Unfinished/unclaimed captures are retained: absence of an observation is not
//! permission to delete evidence of an uncertain effect.
use std::{
    io::{self, Write},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Session, SessionError};

const CHUNK_BYTES: usize = 256 * 1024;
#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) const MEMORY_CAPTURE_BUDGET: usize = 16 * 1024 * 1024;
const ROW_OVERHEAD: usize = 512;

#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn retained_cost(connection: &Connection) -> Result<usize, SessionError> {
    let cost: i64 = connection.query_row(
        "SELECT (SELECT coalesce(sum(length(body) + ?1), 0) FROM artifact_chunks)
                + (SELECT coalesce(sum(length(CAST(label AS BLOB)) + length(source)
                    + coalesce(length(receipt), 0) + ?1), 0) FROM artifacts)",
        [ROW_OVERHEAD as i64],
        |row| row.get(0),
    )?;
    usize::try_from(cost).map_err(|_| SessionError::ArtifactStorageFull)
}
pub(crate) const PAGE_BYTES: usize = 16 * 1024;

#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn initialize(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(&format!(
        "CREATE TABLE artifacts (id TEXT PRIMARY KEY, label TEXT NOT NULL, source BLOB NOT NULL, receipt BLOB);
         CREATE TABLE artifact_chunks (artifact TEXT NOT NULL REFERENCES artifacts(id), byte_offset INTEGER NOT NULL CHECK(byte_offset>=0), body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND {CHUNK_BYTES}), checksum TEXT NOT NULL, PRIMARY KEY(artifact, byte_offset));"
    ))
}

/// A receipt for retained bytes, not authorization to read them. Readers must
/// establish the source observation and its visibility independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub id: uuid::Uuid,
    pub label: String,
    pub bytes: u64,
    pub sha256: String,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPage {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub next_offset: Option<u64>,
}

impl ArtifactPage {
    /// A UTF-8 view of the page. A final incomplete character can be deferred
    /// to the next read at `offset + text.len()`. At EOF it is invalid UTF-8.
    /// The caller is responsible for making text safe for its display surface.
    pub fn utf8_prefix(&self) -> Option<&str> {
        match std::str::from_utf8(&self.bytes) {
            Ok(text) => Some(text),
            Err(error)
                if error.error_len().is_none()
                    && error.valid_up_to() > 0
                    && self.next_offset.is_some() =>
            {
                std::str::from_utf8(&self.bytes[..error.valid_up_to()]).ok()
            }
            Err(_) => None,
        }
    }
}

/// Narrow capture capability. Keeping it keeps the Session writer lease alive.
#[derive(Clone)]
pub struct ArtifactSink(Arc<Session>, Option<CaptureOrigin>);

#[derive(Clone, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum CaptureOrigin {
    Tool(crate::ToolOrigin),
    UserShell { admission_entry: u64 },
}

pub struct ArtifactWriter {
    sink: ArtifactSink,
    id: uuid::Uuid,
    label: String,
    pending: Vec<u8>,
    hash: Sha256,
    bytes: u64,
    committed: u64,
    failed: bool,
    io: Arc<crate::operation::OperationOwner>,
}

impl Session {
    /// Stream the exact captured bytes from a committed result in a saved
    /// Session, without opening it for writing or repairing history. This
    /// operator API does not grant model history access.
    pub fn export_artifact(
        path: impl AsRef<std::path::Path>,
        id: uuid::Uuid,
        mut output: impl Write,
    ) -> Result<ArtifactRef, SessionError> {
        let connection = open_export_source(path.as_ref())?;
        let snapshot = connection.unchecked_transaction()?;
        super::read_header(&snapshot)?;
        let reference = committed_reference(&snapshot, id)?;
        stream_capture(&snapshot, &reference, &mut output)?;
        Ok(reference)
    }

    /// Explicitly export a committed observation from this live Session.
    /// In-memory captures are bounded, so release the Store before calling
    /// caller-provided output; saved captures stream from a separate cut.
    pub fn export_live_artifact(
        &self,
        id: uuid::Uuid,
        mut output: impl Write,
    ) -> Result<ArtifactRef, SessionError> {
        if let Ok(path) = self.file_path() {
            return Self::export_artifact(path, id, output);
        }
        let (reference, bytes) = {
            let store = self.lock_store()?;
            let reference = committed_reference(&store.connection, id)?;
            let mut bytes = Vec::new();
            stream_capture(&store.connection, &reference, &mut bytes)?;
            (reference, bytes)
        };
        output.write_all(&bytes)?;
        Ok(reference)
    }

    // Read through a separate snapshot, without holding the writer mutex.
    fn stream_artifact(
        &self,
        reference: &ArtifactRef,
        output: impl Write,
    ) -> Result<(), SessionError> {
        let connection = open_export_source(self.file_path()?)?;
        let snapshot = connection.unchecked_transaction()?;
        if super::read_header(&snapshot)?.id != self.id() {
            return Err(SessionError::InvalidDatabase);
        }
        stream_capture(&snapshot, reference, output)
    }

    pub fn artifact_sink(self: &Arc<Self>) -> ArtifactSink {
        ArtifactSink(self.clone(), None)
    }

    /// Operator-level bounded inspection. Model tools must first authorize a
    /// committed source coordinate; the capture sink deliberately has no reader.
    pub fn read_artifact(
        &self,
        reference: &ArtifactRef,
        offset: u64,
        limit: usize,
    ) -> Result<ArtifactPage, SessionError> {
        let store = self.lock_store()?;
        read_page(&store.connection, reference, offset, limit)
    }
}

fn committed_reference(
    connection: &Connection,
    id: uuid::Uuid,
) -> Result<ArtifactRef, SessionError> {
    // A UUID string only prefilters candidates. Only a typed committed
    // result can vouch for a capture, never arbitrary JSON or a receipt.
    let mut candidates = connection.prepare("SELECT seq FROM entries WHERE instr(body, ?1) > 0")?;
    let mut rows = candidates.query([id.to_string().as_bytes()])?;
    while let Some(row) = rows.next()? {
        let entry =
            u64::try_from(row.get::<_, i64>(0)?).map_err(|_| SessionError::InvalidHistory)?;
        let result = super::read_entry(connection, entry)?;
        if let Some(reference) = references(&result)
            .iter()
            .find(|reference| reference.id == id)
        {
            return Ok(reference.clone());
        }
    }
    Err(SessionError::ArtifactNotReferenced(id))
}

fn open_export_source(path: &std::path::Path) -> Result<Connection, SessionError> {
    let path = super::database_path(path)?;
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    super::configure_connection(&connection)?;
    Ok(connection)
}

fn stream_capture(
    connection: &Connection,
    reference: &ArtifactRef,
    mut output: impl Write,
) -> Result<(), SessionError> {
    validate(connection, reference)?;
    scan_chunks(connection, reference, |_, body, _| {
        output.write_all(body)?;
        Ok(())
    })
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn chunk_checksum(id: uuid::Uuid, offset: u64, bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(id.as_bytes());
    hash.update(offset.to_be_bytes());
    hash.update(bytes);
    format!("{:x}", hash.finalize())
}

impl ArtifactSink {
    /// Whether a convenience copy outside the journal may be retained.
    pub fn supports_disk_copy(&self) -> bool {
        self.0.is_persisted()
    }

    pub(crate) fn for_tool(mut self, origin: crate::ToolOrigin) -> Self {
        self.1 = Some(CaptureOrigin::Tool(origin));
        self
    }

    pub(super) fn for_shell(mut self, admission_entry: u64) -> Self {
        self.1 = Some(CaptureOrigin::UserShell { admission_entry });
        self
    }

    fn check_origin(&self) -> io::Result<()> {
        if matches!(&self.1, Some(CaptureOrigin::Tool(origin)) if origin.session() != self.0.id()) {
            return Err(io::Error::other(
                "artifact sink belongs to a different Session",
            ));
        }
        Ok(())
    }

    pub fn start(&self, label: impl Into<String>) -> io::Result<ArtifactWriter> {
        self.check_origin()?;
        let owner = self.0.storage.register().map_err(io_error)?;
        Ok(ArtifactWriter {
            sink: self.clone(),
            id: uuid::Uuid::new_v4(),
            label: label.into(),
            pending: Vec::with_capacity(CHUNK_BYTES),
            hash: Sha256::new(),
            bytes: 0,
            committed: 0,
            failed: false,
            io: owner,
        })
    }

    /// For an already-owned blocking worker. Async producers use write_bytes
    /// and finish_async instead; neither API detaches fallible storage work.
    pub fn capture(&self, label: &str, bytes: &[u8]) -> io::Result<ArtifactRef> {
        let mut writer = self.start(label)?;
        writer.write_all(bytes)?;
        writer.finish(true)
    }

    fn append(
        &self,
        id: uuid::Uuid,
        label: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), SessionError> {
        let mut store = self.0.lock_store()?;
        let source = serde_json::to_vec(&self.1)?;
        let sql_offset = i64::try_from(offset).map_err(|_| SessionError::InvalidArtifactRange)?;
        let mut cost = bytes.len().saturating_add(ROW_OVERHEAD);
        if offset == 0 {
            cost = cost
                .saturating_add(ROW_OVERHEAD)
                .saturating_add(label.len())
                .saturating_add(source.len());
        }
        store.artifact_transaction(cost, |tx, _| {
            tx.execute(
                "INSERT OR IGNORE INTO artifacts(id,label,source) VALUES (?1,?2,?3)",
                params![id.to_string(), label, source],
            )?;
            let unfinished: bool = tx.query_row(
                "SELECT receipt IS NULL FROM artifacts WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )?;
            if !unfinished {
                return Err(SessionError::Storage("artifact is already finalized".into()));
            }
            tx.execute(
                "INSERT INTO artifact_chunks(artifact, byte_offset, body, checksum) VALUES (?1,?2,?3,?4)",
                params![id.to_string(), sql_offset, bytes, chunk_checksum(id, offset, bytes)],
            )?;
            Ok(())
        })
    }
}

impl ArtifactWriter {
    fn check(&self) -> io::Result<()> {
        self.sink.check_origin()?;
        if self.failed {
            Err(io::Error::other(
                "artifact capture failed or its write wait was cancelled",
            ))
        } else {
            Ok(())
        }
    }

    fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("artifact length overflow"))?;
        self.hash.update(bytes);
        self.pending.extend_from_slice(bytes);
        Ok(())
    }

    /// Buffered async ingestion. Cancellation poisons an in-flight flush so a
    /// later finish cannot publish a success-shaped receipt for uncertain bytes.
    pub async fn write_bytes(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        while !bytes.is_empty() {
            let n = bytes.len().min(CHUNK_BYTES - self.pending.len());
            self.record(&bytes[..n])?;
            bytes = &bytes[n..];
            if self.pending.len() == CHUNK_BYTES {
                self.failed = true;
                let data = std::mem::replace(&mut self.pending, Vec::with_capacity(CHUNK_BYTES));
                let sink = self.sink.clone();
                let id = self.id;
                let offset = self.committed;
                let written = data.len() as u64;
                let label = self.label.clone();
                self.sink
                    .0
                    .storage
                    .run(&self.io, super::storage::Access::ReadWrite, move || {
                        sink.append(id, &label, offset, &data)
                    })
                    .await
                    .map_err(io::Error::other)?;
                self.committed += written;
                self.failed = false;
            }
        }
        Ok(())
    }

    pub fn finish(self, complete: bool) -> io::Result<ArtifactRef> {
        let owner = self.io.clone();
        let _idle = self.sink.0.storage.reserve_sync(&owner).map_err(io_error)?;
        self.finish_storage(complete)
    }

    fn finish_storage(mut self, complete: bool) -> io::Result<ArtifactRef> {
        self.flush_storage()?;
        let reference = ArtifactRef {
            id: self.id,
            label: self.label,
            bytes: self.bytes,
            sha256: format!("{:x}", self.hash.finalize()),
            complete,
        };
        let mut store = self.sink.0.lock_store().map_err(io::Error::other)?;
        let receipt = serde_json::to_vec(&reference).map_err(io_error)?;
        let source = serde_json::to_vec(&self.sink.1).map_err(io_error)?;
        let mut cost = receipt.len();
        if reference.bytes == 0 {
            cost = cost
                .saturating_add(ROW_OVERHEAD)
                .saturating_add(reference.label.len())
                .saturating_add(source.len());
        }
        store.artifact_transaction(cost, |tx, _| {
            let changed = tx.execute("INSERT INTO artifacts(id, receipt,label,source) VALUES (?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET receipt=excluded.receipt WHERE artifacts.receipt IS NULL AND artifacts.label=excluded.label AND artifacts.source=excluded.source",
                params![reference.id.to_string(), receipt, reference.label, source])?;
            if changed != 1 {
                return Err(SessionError::Storage("artifact is already finalized".into()));
            }
            Ok(())
        }).map_err(io::Error::other)?;
        Ok(reference)
    }

    pub async fn finish_async(self, complete: bool) -> io::Result<ArtifactRef> {
        let owner = self.io.clone();
        let session = self.sink.0.clone();
        session
            .storage
            .run(&owner, super::storage::Access::ReadWrite, move || {
                self.finish_storage(complete).map_err(SessionError::from)
            })
            .await
            .map_err(io::Error::other)
    }

    /// Seal the durable capture before optionally making a convenience copy.
    /// A copy failure does not invalidate the receipt or change its coverage.
    pub async fn finish_with_copy_async(
        self,
        complete: bool,
        mut output: impl Write + Send + 'static,
    ) -> io::Result<(ArtifactRef, io::Result<()>)> {
        let owner = self.io.clone();
        let session = self.sink.0.clone();
        let reader = session.clone();
        session
            .storage
            .run(&owner, super::storage::Access::ReadWrite, move || {
                let reference = self.finish_storage(complete)?;
                let copied = reader
                    .stream_artifact(&reference, &mut output)
                    .map_err(io_error)
                    .and_then(|()| output.flush());
                Ok::<_, SessionError>((reference, copied))
            })
            .await
            .map_err(io::Error::other)
    }

    fn flush_storage(&mut self) -> io::Result<()> {
        self.check()?;
        if !self.pending.is_empty() {
            self.failed = true;
            self.sink
                .append(self.id, &self.label, self.committed, &self.pending)
                .map_err(io::Error::other)?;
            self.committed += self.pending.len() as u64;
            self.pending.clear();
            self.failed = false;
        }
        Ok(())
    }
}

impl Write for ArtifactWriter {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        self.check()?;
        let len = bytes.len();
        while !bytes.is_empty() {
            let n = bytes.len().min(CHUNK_BYTES - self.pending.len());
            self.record(&bytes[..n])?;
            bytes = &bytes[n..];
            if self.pending.len() == CHUNK_BYTES {
                self.flush()?;
            }
        }
        Ok(len)
    }
    fn flush(&mut self) -> io::Result<()> {
        let owner = self.io.clone();
        let _idle = self.sink.0.storage.reserve_sync(&owner).map_err(io_error)?;
        self.flush_storage()
    }
}

/// Resolve only typed observations. Opaque JSON fields named artifacts are
/// never evidence custody, and private shell admissions cannot grant reads.
pub(super) fn history_reference(
    connection: &Connection,
    entry: u64,
    upper: u64,
    index: usize,
) -> Result<ArtifactRef, SessionError> {
    let (kind, private): (String, Option<bool>) = connection.query_row("SELECT json_extract(body,'$.kind'), json_extract(body,'$.data.exclude_from_context') FROM entries WHERE seq=?1", [i64::try_from(entry).map_err(|_| SessionError::InvalidHistory)?], |row| Ok((row.get(0)?,row.get(1)?)))?;
    let (coordinate, path) = match (kind.as_str(), private) {
        ("tool_result", _) => (entry, "$.data.result.outcome.output.artifacts"),
        ("user_shell_admitted", Some(false)) => {
            let (coordinate, _) = super::store::shell_settlement(connection, entry, upper)?
                .ok_or(SessionError::InvalidContextPoint)?;
            (coordinate, "$.data.outcome.output.artifacts")
        }
        _ => return Err(SessionError::InvalidContextPoint),
    };
    observation_reference(connection, coordinate, path, index)?
        .ok_or(SessionError::InvalidContextPoint)
}

pub(super) fn observation_reference(
    connection: &Connection,
    entry: u64,
    path: &str,
    index: usize,
) -> Result<Option<ArtifactRef>, SessionError> {
    let encoded: Option<String> = connection.query_row(
        "SELECT CAST(body AS TEXT) -> ?2 FROM entries WHERE seq=?1",
        params![
            i64::try_from(entry).map_err(|_| SessionError::InvalidHistory)?,
            format!("{path}[{index}]")
        ],
        |row| row.get(0),
    )?;
    encoded
        .map(|encoded| serde_json::from_str(&encoded).map_err(SessionError::from))
        .transpose()
}

pub(super) fn observation_count(
    connection: &Connection,
    entry: u64,
    path: &str,
) -> Result<usize, SessionError> {
    let count: i64 = connection.query_row(
        "SELECT coalesce(json_array_length(CAST(body AS TEXT),?2),0) FROM entries WHERE seq=?1",
        params![
            i64::try_from(entry).map_err(|_| SessionError::InvalidHistory)?,
            path
        ],
        |row| row.get(0),
    )?;
    usize::try_from(count).map_err(|_| SessionError::InvalidHistory)
}

pub(super) fn references(entry: &super::SessionEntry) -> &[ArtifactRef] {
    use super::{SessionEntry, UserShellOutcome};
    match entry {
        SessionEntry::ToolResult {
            result:
                crate::ToolSettlement {
                    outcome: crate::ToolOutcome::Observed { output, .. },
                    ..
                },
            ..
        }
        | SessionEntry::ChildToolResult {
            outcome: crate::ChildOutcome::Observed { output },
            ..
        }
        | SessionEntry::UserShellSettled {
            outcome: UserShellOutcome::Observed { output },
            ..
        } => &output.artifacts,
        _ => &[],
    }
}

#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn copy(
    source: &Connection,
    target: &Connection,
    entries: &[super::SessionEntry],
) -> Result<(), SessionError> {
    let mut copied = std::collections::BTreeSet::new();
    for reference in entries.iter().flat_map(references) {
        if !copied.insert(reference.id) {
            continue;
        }
        validate(source, reference)?;
        let (label, origin): (String, Vec<u8>) = source.query_row(
            "SELECT label,source FROM artifacts WHERE id=?1",
            [reference.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        target.execute(
            "INSERT INTO artifacts(id,receipt,label,source) VALUES (?1,?2,?3,?4)",
            params![
                reference.id.to_string(),
                serde_json::to_vec(reference)?,
                label,
                origin
            ],
        )?;
        scan_chunks(source, reference, |offset, body, hash| {
            target.execute(
                "INSERT INTO artifact_chunks(artifact,byte_offset,body,checksum) VALUES (?1,?2,?3,?4)",
                params![reference.id.to_string(), offset, body, hash],
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

// Whole-artifact readers share a single ordered scan. Verify each chunk before
// handing it off, then check the stream against the previously validated receipt.
fn scan_chunks(
    connection: &Connection,
    reference: &ArtifactRef,
    mut visit: impl FnMut(i64, &[u8], &str) -> Result<(), SessionError>,
) -> Result<(), SessionError> {
    let mut statement = connection.prepare(
        "SELECT byte_offset,body,checksum FROM artifact_chunks WHERE artifact=?1 ORDER BY byte_offset",
    )?;
    let mut rows = statement.query([reference.id.to_string()])?;
    let mut bytes = 0u64;
    let mut digest = Sha256::new();
    while let Some(row) = rows.next()? {
        let offset: i64 = row.get(0)?;
        let body = row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| SessionError::InvalidHistory)?;
        let hash = row
            .get_ref(2)?
            .as_str()
            .map_err(|_| SessionError::InvalidHistory)?;
        let end = bytes
            .checked_add(body.len() as u64)
            .ok_or(SessionError::InvalidHistory)?;
        if u64::try_from(offset).ok() != Some(bytes)
            || body.is_empty()
            || body.len() > CHUNK_BYTES
            || end > reference.bytes
            || chunk_checksum(reference.id, bytes, body) != hash
        {
            return Err(SessionError::InvalidHistory);
        }
        digest.update(body);
        visit(offset, body, hash)?;
        bytes = end;
    }
    if bytes != reference.bytes || format!("{:x}", digest.finalize()) != reference.sha256 {
        return Err(SessionError::InvalidHistory);
    }
    Ok(())
}

pub(super) fn validate(
    connection: &Connection,
    reference: &ArtifactRef,
) -> Result<(), SessionError> {
    if reference.id.is_nil()
        || reference.sha256.len() != 64
        || !reference
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SessionError::InvalidHistory);
    }
    let receipt: Option<Option<Vec<u8>>> = connection
        .query_row(
            "SELECT receipt FROM artifacts WHERE id=?1",
            [reference.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let encoded = receipt
        .flatten()
        .ok_or(SessionError::ArtifactUnavailable(reference.id))?;
    if serde_json::from_slice::<ArtifactRef>(&encoded)? != *reference {
        return Err(SessionError::InvalidHistory);
    }
    Ok(())
}

/// The caller has already authorized this exact source observation. Page checks
/// covered chunks, not the entire artifact per page. SHA receipts detect capture
/// and copy defects; SQLite plus hashes are not hostile-host tamper protection.
pub(super) fn read_page(
    connection: &Connection,
    reference: &ArtifactRef,
    offset: u64,
    limit: usize,
) -> Result<ArtifactPage, SessionError> {
    validate(connection, reference)?;
    if offset > reference.bytes || !(1..=PAGE_BYTES).contains(&limit) {
        return Err(SessionError::InvalidArtifactRange);
    }
    let end = offset.saturating_add(limit as u64).min(reference.bytes);
    let mut data = Vec::with_capacity(limit);
    let mut cursor = offset;
    let corrupt = |reason| SessionError::CorruptArtifact {
        id: reference.id,
        reason,
    };
    if end > offset {
        let mut statement = connection.prepare("SELECT byte_offset,body,checksum FROM artifact_chunks WHERE artifact=?1 AND byte_offset >= (SELECT max(byte_offset) FROM artifact_chunks WHERE artifact=?1 AND byte_offset<=?2) AND byte_offset<?3 ORDER BY byte_offset")?;
        let mut rows = statement.query(params![
            reference.id.to_string(),
            i64::try_from(offset).map_err(|_| SessionError::InvalidHistory)?,
            i64::try_from(end).map_err(|_| SessionError::InvalidHistory)?
        ])?;
        while let Some(row) = rows.next()? {
            let start =
                u64::try_from(row.get::<_, i64>(0)?).map_err(|_| SessionError::InvalidHistory)?;
            let body: Vec<u8> = row.get(1)?;
            let hash: String = row.get(2)?;
            let chunk_end = start
                .checked_add(body.len() as u64)
                .ok_or(SessionError::InvalidHistory)?;
            if body.is_empty()
                || body.len() > CHUNK_BYTES
                || (!data.is_empty() && start != cursor)
                || start > cursor
                || chunk_end <= cursor
                || chunk_end > reference.bytes
            {
                return Err(corrupt("invalid chunk range"));
            }
            if chunk_checksum(reference.id, start, &body) != hash {
                return Err(corrupt("chunk checksum mismatch"));
            }
            let next = end.min(chunk_end);
            data.extend_from_slice(&body[(cursor - start) as usize..(next - start) as usize]);
            cursor = next;
        }
    }
    if cursor != end {
        return Err(corrupt("missing bytes in the requested range"));
    }
    Ok(ArtifactPage {
        offset,
        bytes: data,
        next_offset: (end < reference.bytes).then_some(end),
    })
}

pub(super) fn page(
    connection: &Connection,
    reference: &ArtifactRef,
    offset: u64,
    limit: usize,
) -> Result<serde_json::Value, SessionError> {
    let page = read_page(connection, reference, offset, limit)?;
    // Defer only an incomplete character at a text page boundary, never malformed
    // bytes at EOF. Tiny, binary or unaligned requests keep the exact raw range.
    let text = page.utf8_prefix().filter(|text| {
        text.chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
    });
    let (encoding, data, data_bytes) = match text {
        Some(text) => ("utf8", serde_json::json!(text), text.len()),
        None => (
            "base64",
            serde_json::json!(STANDARD.encode(&page.bytes)),
            page.bytes.len(),
        ),
    };
    let end = offset + data_bytes as u64;
    let end_label = reference.label.floor_char_boundary(128);
    Ok(serde_json::json!({
        "artifact_id": reference.id,
        "label": &reference.label[..end_label],
        "label_truncated": end_label < reference.label.len(),
        "total_bytes": reference.bytes,
        "sha256": reference.sha256,
        "complete": reference.complete,
        "offset": offset,
        "encoding": encoding,
        "data": data,
        "data_bytes": data_bytes,
        "next_offset": (end < reference.bytes).then_some(end),
    }))
}
