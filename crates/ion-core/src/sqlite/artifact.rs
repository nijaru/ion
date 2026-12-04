use std::io::{self, Read};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{int, uint};
use crate::journal::storage;
use crate::{ArtifactId, ArtifactRef, JournalError};

const CHUNK: usize = 64 * 1024;

pub(super) fn write(
    db: &Connection,
    id: ArtifactId,
    mut reader: impl Read,
    complete: bool,
) -> Result<ArtifactRef, JournalError> {
    let old = metadata(db, &id)?;
    if old.is_none() {
        db.execute(
            "INSERT INTO artifacts (id, bytes, sha256, complete) VALUES (?1, 0, ?2, ?3)",
            params![id.0, [0_u8; 32], complete],
        )
        .map_err(storage)?;
    }
    let mut stmt = db
        .prepare("INSERT INTO artifact_chunks (artifact_id, chunk_idx, data) VALUES (?1, ?2, ?3)")
        .map_err(storage)?;
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buf = vec![0; CHUNK];
    loop {
        let n = io::copy(&mut reader.by_ref().take(CHUNK as u64), &mut &mut buf[..])
            .map_err(storage)?;
        if n == 0 {
            break;
        }
        let data = &buf[..n as usize];
        hash.update(data);
        if old.is_none() {
            stmt.execute(params![id.0, int(bytes / CHUNK as u64)?, data])
                .map_err(storage)?;
        }
        bytes = bytes
            .checked_add(n)
            .ok_or_else(|| storage("artifact is too large"))?;
    }
    let span = ArtifactRef {
        id,
        bytes,
        sha256: hash.finalize().into(),
        complete,
    };
    if let Some(old) = old {
        return if old == span {
            Ok(old)
        } else {
            Err(storage("artifact ID already sealed"))
        };
    }
    db.execute(
        "UPDATE artifacts SET bytes = ?2, sha256 = ?3 WHERE id = ?1",
        params![span.id.0, int(span.bytes)?, span.sha256],
    )
    .map_err(storage)?;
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
