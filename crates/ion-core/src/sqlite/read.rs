use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Rows, params};

use super::{FORMAT, artifact, uint};
use crate::journal::storage;
use crate::{
    ActiveTurnSummary, ArtifactId, Entry, JournalError, JournalHead, KeyReceipt, Record,
    RequestKey, Seq, SessionId, TurnId, WallMs, fold_head,
};

pub struct SqliteHistory {
    db: Connection,
}

impl SqliteHistory {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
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

    pub fn unfinished_turn(&self) -> Result<Option<ActiveTurnSummary>, JournalError> {
        Ok(self.head()?.active)
    }
}

struct Meta {
    session: SessionId,
    authority_hash: Option<[u8; 32]>,
    last_activity_ms: Option<WallMs>,
}

fn meta(db: &Connection) -> Result<Meta, JournalError> {
    let (id, format, hash, ms) = db
        .query_row(
            "SELECT session_id, format_version, authority_hash, last_activity_ms FROM meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)?, row.get(2)?, row.get::<_, Option<i64>>(3)?)),
        )
        .map_err(storage)?;
    if format != FORMAT {
        return Err(storage(format!("unsupported journal format {format}")));
    }
    Ok(Meta {
        session: SessionId(id),
        authority_hash: hash,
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
        authority_hash,
        last_activity_ms,
    } = meta(&tx)?;
    let rev = rev(&tx)?;
    let turn: Option<i64> = tx
        .query_row("SELECT max(turn) FROM entries", [], |row| row.get(0))
        .map_err(storage)?;
    let next_turn = TurnId(turn.map(uint).transpose()?.unwrap_or(0).saturating_add(1));
    let mut head = JournalHead {
        session,
        rev,
        next_turn,
        last_activity_ms,
        active: None,
        authority_hash,
    };
    if let Some(turn) = turn {
        let ended: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE turn = ?1 AND kind = 'turn_ended')",
                [turn],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !ended {
            // A rowid range preserves journal order without sorting the turn's payloads.
            let mut stmt = tx
                .prepare(
                    "SELECT seq, body FROM entries NOT INDEXED
                     WHERE seq >= (SELECT seq FROM entries WHERE turn = ?1 AND kind = 'turn_started'
                                   ORDER BY seq DESC LIMIT 1)
                       AND turn = ?1 ORDER BY seq",
                )
                .map_err(storage)?;
            let records = read_records(stmt.query([turn]).map_err(storage)?)?;
            head.active = fold_head(head.session.clone(), &records).active;
        }
    }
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
        let seq = Seq(uint(row.get(0).map_err(storage)?)?);
        let buf = row
            .get_ref(1)
            .map_err(storage)?
            .as_blob()
            .map_err(storage)?;
        out.push(Record {
            seq,
            entry: serde_json::from_slice(buf).map_err(storage)?,
        });
    }
    Ok(out)
}

pub(super) fn key_hash(
    db: &Connection,
    key: &RequestKey,
) -> Result<Option<[u8; 32]>, JournalError> {
    db.query_row(
        "SELECT input_hash FROM entries WHERE req_key = ?1",
        [&key.0],
        |row| row.get(0),
    )
    .optional()
    .map_err(storage)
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
