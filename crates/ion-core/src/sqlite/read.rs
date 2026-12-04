use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Rows, params};

use super::{FORMAT, artifact, reject_hard_links, uint};
use crate::journal::{apply_entry, storage, validate_cut};
use crate::{
    ActiveTurnSummary, ArtifactId, Entry, JournalError, JournalHead, KeyReceipt, Record,
    RequestKey, Seq, SessionId, TurnId, WallMs,
};

pub struct SqliteHistory {
    db: Connection,
}

impl SqliteHistory {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = path.as_ref();
        reject_hard_links(path)?;
        let db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(storage)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(storage)?;
        session(&db)?;
        Ok(Self { db })
    }

    pub fn rev(&self) -> Result<Seq, JournalError> {
        rev(&self.db)
    }

    pub fn head(&self) -> Result<JournalHead, JournalError> {
        head(&self.db)
    }

    pub fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        page(&self.db, after, limit)
    }

    pub fn artifact_slice(
        &self,
        id: &ArtifactId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(storage)?;
        artifact::slice(&tx, id, offset, len)
    }

    pub fn unfinished_turn(&self) -> Result<Option<Arc<ActiveTurnSummary>>, JournalError> {
        Ok(self.head()?.active)
    }
}

struct Meta {
    session: SessionId,
    last_turn: i64,
    last_activity_ms: Option<WallMs>,
}

fn meta(db: &Connection) -> Result<Meta, JournalError> {
    let (id, format, last_turn, ms) = db
        .query_row(
            "SELECT session_id, format_version, last_turn, last_activity_ms FROM meta WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)?,
                    row.get(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .map_err(storage)?;
    if format != FORMAT {
        return Err(storage(format!("unsupported journal format {format}")));
    }
    Ok(Meta {
        session: SessionId(id),
        last_turn,
        last_activity_ms: ms.map(uint).transpose()?.map(WallMs),
    })
}

pub(super) fn session(db: &Connection) -> Result<SessionId, JournalError> {
    Ok(meta(db)?.session)
}

pub(super) fn rev(db: &Connection) -> Result<Seq, JournalError> {
    db.query_row("SELECT coalesce(max(seq), 0) FROM entries", [], |row| {
        row.get(0)
    })
    .map_err(storage)
    .and_then(uint)
    .map(Seq)
}

pub(super) fn head(db: &Connection) -> Result<JournalHead, JournalError> {
    let tx = db.unchecked_transaction().map_err(storage)?;
    let Meta {
        session,
        last_turn,
        last_activity_ms,
    } = meta(&tx)?;
    let rev = rev(&tx)?;
    let mut head = JournalHead::empty(session);
    head.rev = rev;
    head.next_turn = TurnId(
        uint(last_turn)?
            .checked_add(1)
            .ok_or_else(|| storage("turn ID exhausted"))?,
    );
    head.last_activity_ms = last_activity_ms;
    let start = tx
        .query_row(
            "SELECT seq FROM entries WHERE turn = ?1 AND kind = 'turn_started'
         AND NOT EXISTS (SELECT 1 FROM entries WHERE turn = ?1 AND kind = 'turn_ended')",
            [last_turn],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(storage)?;
    if let Some(start) = start {
        head.rev = Seq(uint(start)?
            .checked_sub(1)
            .ok_or_else(|| storage("invalid turn start revision"))?);
        head.next_turn = TurnId(uint(last_turn)?);
        let mut stmt = tx
            .prepare("SELECT seq, body FROM entries WHERE seq >= ?1 ORDER BY seq")
            .map_err(storage)?;
        let mut rows = stmt.query([start]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            apply_entry(&mut head, &record(row)?)?;
        }
    }
    validate_cut(&head)?;
    Ok(head)
}

pub(super) fn page(db: &Connection, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
    let Ok(after) = i64::try_from(after.0) else {
        return Ok(Vec::new());
    };
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = db
        .prepare("SELECT seq, body FROM entries WHERE seq > ?1 ORDER BY seq LIMIT ?2")
        .map_err(storage)?;
    read_records(stmt.query(params![after, limit]).map_err(storage)?)
}

fn read_records(mut rows: Rows<'_>) -> Result<Vec<Record>, JournalError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(storage)? {
        out.push(record(row)?);
    }
    Ok(out)
}

fn record(row: &rusqlite::Row<'_>) -> Result<Record, JournalError> {
    let seq = Seq(uint(row.get(0).map_err(storage)?)?);
    let buf = row
        .get_ref(1)
        .map_err(storage)?
        .as_blob()
        .map_err(storage)?;
    Ok(Record {
        seq,
        entry: serde_json::from_slice(buf).map_err(storage)?,
    })
}

pub(super) fn lookup_key(
    db: &Connection,
    key: &RequestKey,
) -> Result<Option<KeyReceipt>, JournalError> {
    db.query_row(
        "SELECT seq, turn, input_hash, (
            SELECT body FROM entries WHERE turn = admission.turn AND kind = 'turn_ended' ORDER BY seq DESC LIMIT 1
        ) FROM entries AS admission WHERE req_key = ?1",
        [&key.0],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get(2)?, row.get::<_, Option<Vec<u8>>>(3)?)),
    ).optional().map_err(storage)?.map(|(seq, turn, input_hash, body)| {
        let ended = match body {
            Some(buf) => match serde_json::from_slice(&buf).map_err(storage)? {
                Entry::TurnEnded { outcome, .. } => Some(outcome),
                _ => return Err(storage("invalid turn outcome record")),
            },
            None => None,
        };
        Ok(KeyReceipt { key: key.clone(), seq: Seq(uint(seq)?), turn: TurnId(uint(turn)?), input_hash, ended })
    }).transpose()
}
