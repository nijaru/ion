use super::{
    Meta, ReopenCut, ReopenIdentity, SqliteHistory, last_binding, last_model, meta, rev,
    root_workspace,
};
use crate::journal::storage;
use crate::sqlite::{int, sqlite, uint};
use crate::{JournalError, Seq, SessionId};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkCut {
    pub session: SessionId,
    pub root: SessionId,
    pub through: Seq,
    pub digest: [u8; 32],
    pub root_workspace: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lineage {
    pub root: SessionId,
    pub parent: Option<ForkCut>,
}

impl SqliteHistory {
    /// A source identity and immutable prefix witness, read at one SQLite cut.
    pub fn fork_cut(&self, through: Seq) -> Result<ForkCut, JournalError> {
        let tx = self.snapshot()?;
        fork_cut(&tx, through)
    }

    /// Resolve a settled prefix before publishing a fork. The writer still
    /// verifies the source digest and settlement when it copies the cut.
    pub fn fork_identity(
        &self,
        session: SessionId,
        through: Seq,
    ) -> Result<ReopenIdentity, JournalError> {
        let tx = self.snapshot()?;
        if through > rev(&tx)? {
            return Err(storage("fork cut exceeds the journal head"));
        }
        // Idle entries (e.g. model selection) can follow the last turn. Only
        // its end settles it, even if the current journal head is now idle.
        let (turn, settled) = tx
            .query_row(
                "SELECT turn, kind = 'turn_ended' FROM entries
                 WHERE seq <= ?1 AND turn IS NOT NULL ORDER BY seq DESC LIMIT 1",
                [int(through.0)?],
                |r| Ok((r.get(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(sqlite)?
            .unwrap_or((0, true));
        if !settled {
            return Err(JournalError::InvalidTransition(format!(
                "fork cut at {through:?} is not a settled boundary"
            )));
        }
        let (workspace, _) = last_binding(&tx, turn, through)?;
        let (model, destination) = last_model(&tx, through)?;
        Ok(ReopenIdentity {
            session,
            rev: through,
            digest: prefix_digest(&tx, through)?,
            workspace,
            model,
            destination,
            // A fork never owns the parent's external conversation.
            agent: None,
            cut: ReopenCut::Idle,
            delegation: None,
        })
    }

    pub fn lineage(&self) -> Result<Lineage, JournalError> {
        let tx = self.snapshot()?;
        lineage(&tx, &meta(&tx)?)
    }

    /// Hash only immutable historical rows, not the branch-local receipt index.
    pub fn settled_signatures(&self, through: Seq) -> Result<Vec<(Seq, [u8; 32])>, JournalError> {
        let (_, sigs) = prefixes(&self.db, through, true)?;
        Ok(sigs)
    }
}

pub(in crate::sqlite) fn fork_cut(db: &Connection, through: Seq) -> Result<ForkCut, JournalError> {
    let meta = meta(db)?;
    let lineage = lineage(db, &meta)?;
    if through > rev(db)? {
        return Err(storage("fork cut exceeds the journal head"));
    }
    Ok(ForkCut {
        session: meta.session,
        root: lineage.root,
        through,
        digest: prefix_digest(db, through)?,
        root_workspace: root_workspace(db)?,
    })
}

pub(super) fn lineage(db: &Connection, meta: &Meta) -> Result<Lineage, JournalError> {
    let parent = db.query_row(
            "SELECT parent_session_id, root_session_id, parent_revision, digest FROM fork_origin WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sqlite)?
        .map(|(session, root, through, digest)| {
            Ok::<_, JournalError>(ForkCut {
                session: SessionId(session),
                root: SessionId(root),
                through: Seq(uint(through)?),
                digest,
                root_workspace: root_workspace(db)?,
            })
        })
        .transpose()?;
    let root = parent
        .as_ref()
        .map_or_else(|| meta.session.clone(), |p| p.root.clone());
    Ok(Lineage { root, parent })
}

pub(super) fn prefix_digest(db: &Connection, through: Seq) -> Result<[u8; 32], JournalError> {
    prefixes(db, through, false).map(|(digest, _)| digest)
}

pub(in crate::sqlite) fn extend(state: [u8; 32], seq: Seq, kind: &str, body: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(state);
    hash.update(seq.0.to_be_bytes());
    hash.update((kind.len() as u64).to_be_bytes());
    hash.update(kind.as_bytes());
    hash.update((body.len() as u64).to_be_bytes());
    hash.update(body);
    hash.finalize().into()
}

// A copied journal can advance independently to the same sequence. Keep
// one derived prefix per journal, never a per-message or search index.
pub(super) fn cached(db: &Connection, at: Seq) -> Result<Option<[u8; 32]>, JournalError> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='journal_tip')",
            [],
            |r| r.get(0),
        )
        .map_err(sqlite)?;
    if !exists {
        return Ok(None);
    }
    db.query_row(
        "SELECT digest FROM journal_tip WHERE id=1 AND seq=?1",
        [int(at.0)?],
        |r| r.get(0),
    )
    .optional()
    .map_err(sqlite)
}

pub(in crate::sqlite) fn tip(db: &Connection, at: Seq) -> Result<[u8; 32], JournalError> {
    if at == Seq(0) {
        return Ok([0; 32]);
    }
    match cached(db, at)? {
        Some(digest) => Ok(digest),
        None => prefix_digest(db, at),
    }
}

pub(in crate::sqlite) fn save_tip(
    db: &Connection,
    at: Seq,
    digest: [u8; 32],
) -> Result<(), JournalError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS journal_tip (
        id INTEGER PRIMARY KEY CHECK(id=1), seq INTEGER NOT NULL, digest BLOB NOT NULL
    )",
    )
    .map_err(sqlite)?;
    db.execute(
        "INSERT OR REPLACE INTO journal_tip VALUES (1, ?1, ?2)",
        rusqlite::params![int(at.0)?, digest],
    )
    .map_err(sqlite)?;
    Ok(())
}

type Signatures = Vec<(Seq, [u8; 32])>;

fn prefixes(
    db: &Connection,
    through: Seq,
    collect: bool,
) -> Result<([u8; 32], Signatures), JournalError> {
    let mut stmt = db
        .prepare("SELECT seq, kind, body FROM entries WHERE seq <= ?1 ORDER BY seq")
        .map_err(sqlite)?;
    let mut rows = stmt.query([int(through.0)?]).map_err(sqlite)?;
    let mut state = [0u8; 32];
    let mut out = Vec::new();
    let mut active = false;
    while let Some(row) = rows.next().map_err(sqlite)? {
        let seq = uint(row.get(0).map_err(sqlite)?)?;
        let kind: String = row.get(1).map_err(sqlite)?;
        let body = row.get_ref(2).map_err(sqlite)?.as_blob().map_err(storage)?;
        state = extend(state, Seq(seq), &kind, body);
        match kind.as_str() {
            "turn_started" | "operator_started" => active = true,
            "turn_ended" => active = false,
            _ => {}
        }
        if collect && !active {
            out.push((Seq(seq), state));
        }
    }
    Ok((state, out))
}
