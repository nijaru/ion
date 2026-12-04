use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{int, uint};
use crate::journal::storage;
use crate::{ArtifactId, ArtifactRef, JournalError};

const CHUNK: usize = 64 * 1024;

pub(super) fn write(
    db: &Connection,
    id: ArtifactId,
    bytes: &[u8],
    complete: bool,
) -> Result<ArtifactRef, JournalError> {
    let sha256 = Sha256::digest(bytes).into();
    let span = ArtifactRef {
        id,
        bytes: bytes.len() as u64,
        sha256,
        complete,
    };
    if let Some(old) = metadata(db, &span.id)? {
        return if old == span {
            Ok(old)
        } else {
            Err(storage("artifact ID already sealed"))
        };
    }
    db.execute(
        "INSERT INTO artifacts (id, bytes, sha256, complete) VALUES (?1, ?2, ?3, ?4)",
        params![span.id.0, int(span.bytes)?, span.sha256, span.complete],
    )
    .map_err(storage)?;
    let mut stmt = db
        .prepare("INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) VALUES (?1, ?2, ?3)")
        .map_err(storage)?;
    for (i, buf) in bytes.chunks(CHUNK).enumerate() {
        stmt.execute(params![span.id.0, int(i as u64)?, buf])
            .map_err(storage)?;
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
    .map_err(storage)?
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
    if end <= offset {
        return Ok(Vec::new());
    }
    let chunk = CHUNK as u64;
    let first = offset / chunk;
    let last = (end - 1) / chunk;
    let mut stmt = db.prepare(
        "SELECT chunk_idx, data FROM artifact_chunks WHERE artifact_id = ?1 AND chunk_idx BETWEEN ?2 AND ?3 ORDER BY chunk_idx",
    ).map_err(storage)?;
    let mut rows = stmt
        .query(params![id.0, int(first)?, int(last)?])
        .map_err(storage)?;
    let mut out = Vec::new();
    for i in first..=last {
        let row = rows
            .next()
            .map_err(storage)?
            .ok_or_else(|| storage("artifact chunk missing"))?;
        let idx = uint(row.get(0).map_err(storage)?)?;
        let buf = row
            .get_ref(1)
            .map_err(storage)?
            .as_blob()
            .map_err(storage)?;
        let base = i * chunk;
        let lo = offset.saturating_sub(base) as usize;
        let hi = (end - base).min(chunk) as usize;
        if idx != i {
            return Err(storage("artifact chunks out of sequence"));
        }
        out.extend_from_slice(
            buf.get(lo..hi)
                .ok_or_else(|| storage("artifact chunk truncated"))?,
        );
    }
    Ok(out)
}
