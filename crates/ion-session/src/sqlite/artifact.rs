use std::io::{self, Read};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{int, sqlite, uint};
use crate::journal::storage;
use crate::{ArtifactId, ArtifactRef, JournalError};

const CHUNK: usize = 64 * 1024;

pub(super) struct Staged {
    span: ArtifactRef,
    chunks: Vec<Vec<u8>>,
}

pub(super) fn stage(
    id: ArtifactId,
    mut reader: impl Read,
    complete: bool,
    promised: Option<u64>,
) -> Result<Staged, JournalError> {
    let mut chunks = Vec::new();
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    loop {
        let mut buf = Vec::new();
        let n = io::copy(&mut reader.by_ref().take(CHUNK as u64), &mut buf).map_err(storage)?;
        if n == 0 {
            break;
        }
        bytes = bytes
            .checked_add(n)
            .ok_or_else(|| storage("artifact is too large"))?;
        if promised.is_some_and(|n| bytes > n) {
            return Err(storage("artifact exceeds promised length"));
        }
        hash.update(&buf);
        chunks.push(buf);
    }
    if complete && promised.is_some_and(|n| bytes != n) {
        return Err(storage("complete artifact is shorter than promised"));
    }
    Ok(Staged {
        span: ArtifactRef {
            id,
            bytes,
            sha256: hash.finalize().into(),
            complete,
        },
        chunks,
    })
}

impl Staged {
    /// Use the existing primary key and verified reseal path, not a second
    /// content index. Don't surface arbitrary caller-supplied IDs in model
    /// stubs or expose a cross-session fingerprint of the captured bytes.
    pub(super) fn for_capture(mut self, session: &crate::SessionId) -> Self {
        use std::fmt::Write;

        if self.span.bytes >= CHUNK as u64 {
            let key = Sha256::new()
                .chain_update(session.0.as_bytes())
                .chain_update([u8::from(self.span.complete)])
                .chain_update(self.span.sha256)
                .finalize();
            let mut id = String::from("capture-");
            for byte in key {
                let _ = write!(id, "{byte:02x}");
            }
            self.span.id = ArtifactId(id);
        }
        self
    }
}

pub(super) fn write(db: &Connection, staged: Staged) -> Result<ArtifactRef, JournalError> {
    let Staged { span, chunks } = staged;
    if let Some(old) = metadata(db, &span.id)? {
        return if old == span {
            verify(db, &old)?;
            Ok(old)
        } else {
            Err(storage("artifact ID already sealed"))
        };
    }
    db.execute(
        "INSERT INTO artifacts (id, bytes, sha256, complete) VALUES (?1, ?2, ?3, ?4)",
        params![span.id.0, int(span.bytes)?, span.sha256, span.complete],
    )
    .map_err(sqlite)?;
    let mut stmt = db
        .prepare("INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) VALUES (?1, ?2, ?3)")
        .map_err(sqlite)?;
    for (i, buf) in chunks.into_iter().enumerate() {
        stmt.execute(params![span.id.0, int(i as u64)?, buf])
            .map_err(sqlite)?;
    }
    Ok(span)
}

pub(super) fn metadata(
    db: &Connection,
    id: &ArtifactId,
) -> Result<Option<ArtifactRef>, JournalError> {
    db.query_row(
        "SELECT bytes, sha256, complete FROM artifacts WHERE id = ?1",
        [&id.0],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(sqlite)?
    .map(|(bytes, sha256, complete)| {
        Ok(ArtifactRef {
            id: id.clone(),
            bytes: uint(bytes)?,
            sha256,
            complete,
        })
    })
    .transpose()
}

pub(super) fn slice(
    db: &Connection,
    id: &ArtifactId,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, JournalError> {
    let span = metadata(db, id)?.ok_or_else(|| storage("artifact not found"))?;
    let end = span.bytes.min(offset.saturating_add(len as u64));
    if offset == 0 && end == span.bytes {
        return full(db, &span);
    }
    if end <= offset {
        return Ok(Vec::new());
    }
    let chunk = CHUNK as u64;
    let first = offset / chunk;
    let last = (end - 1) / chunk;
    let mut stmt = db.prepare(
        "SELECT chunk_idx, data FROM artifact_chunks WHERE artifact_id = ?1 AND chunk_idx BETWEEN ?2 AND ?3 ORDER BY chunk_idx",
    ).map_err(sqlite)?;
    let mut rows = stmt
        .query(params![id.0, int(first)?, int(last)?])
        .map_err(sqlite)?;
    let mut out = Vec::new();
    for i in first..=last {
        let row = rows
            .next()
            .map_err(sqlite)?
            .ok_or_else(|| storage("artifact chunk missing"))?;
        let idx = uint(row.get(0).map_err(sqlite)?)?;
        let buf = row.get_ref(1).map_err(sqlite)?.as_blob().map_err(storage)?;
        let base = i * chunk;
        let lo = offset.saturating_sub(base) as usize;
        let hi = (end - base).min(chunk) as usize;
        if idx != i || buf.len() as u64 != (span.bytes - base).min(chunk) {
            return Err(storage("artifact chunk has invalid index or length"));
        }
        out.extend_from_slice(
            buf.get(lo..hi)
                .ok_or_else(|| storage("artifact chunk truncated"))?,
        );
    }
    Ok(out)
}

fn full(db: &Connection, span: &ArtifactRef) -> Result<Vec<u8>, JournalError> {
    let mut out = Vec::new();
    scan(db, span, |_, data| {
        out.extend_from_slice(data);
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn verify(db: &Connection, span: &ArtifactRef) -> Result<(), JournalError> {
    scan(db, span, |_, _| Ok(()))
}

pub(super) fn copy(
    src: &Connection,
    dst: &Connection,
    span: &ArtifactRef,
) -> Result<(), JournalError> {
    if metadata(src, &span.id)?.as_ref() != Some(span) {
        return Err(storage("fork references a missing or mismatched artifact"));
    }
    dst.execute(
        "INSERT INTO artifacts (id, bytes, sha256, complete) VALUES (?1, ?2, ?3, ?4)",
        params![span.id.0, int(span.bytes)?, span.sha256, span.complete],
    )
    .map_err(sqlite)?;
    let mut insert = dst
        .prepare("INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) VALUES (?1, ?2, ?3)")
        .map_err(sqlite)?;
    scan(src, span, |i, data| {
        insert
            .execute(params![span.id.0, int(i)?, data])
            .map_err(sqlite)?;
        Ok(())
    })
}

fn scan(
    db: &Connection,
    span: &ArtifactRef,
    mut visit: impl FnMut(u64, &[u8]) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
    let mut stmt = db
        .prepare(
            "SELECT chunk_idx, data FROM artifact_chunks WHERE artifact_id = ?1 ORDER BY chunk_idx",
        )
        .map_err(sqlite)?;
    let mut rows = stmt.query([&span.id.0]).map_err(sqlite)?;
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut i = 0;
    while let Some(row) = rows.next().map_err(sqlite)? {
        let idx = uint(row.get(0).map_err(sqlite)?)?;
        let data = row.get_ref(1).map_err(sqlite)?.as_blob().map_err(storage)?;
        let remaining = span.bytes.saturating_sub(bytes);
        if idx != i || remaining == 0 || data.len() as u64 != remaining.min(CHUNK as u64) {
            return Err(storage("artifact chunk has invalid index or length"));
        }
        hash.update(data);
        bytes += data.len() as u64;
        visit(i, data)?;
        i += 1;
    }
    if bytes != span.bytes || <[u8; 32]>::from(hash.finalize()) != span.sha256 {
        return Err(storage("artifact length or digest mismatch"));
    }
    Ok(())
}
