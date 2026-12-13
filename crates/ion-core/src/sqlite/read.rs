use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Rows, Transaction, params};
use sha2::{Digest, Sha256};

use super::{
    CONTEXT_ENTRIES, LEGACY_FORMAT, LINEAGE_FORMAT, WORKSPACE_FORMAT, artifact, int,
    permissions::verify_regular, sqlite, uint,
};
use crate::journal::{apply_entry, input_hash, storage, validate_cut};
use crate::{
    ActiveTurnSummary, ArtifactId, Entry, JournalError, JournalHead, KeyReceipt, Record,
    RequestKey, Seq, SessionId, TurnId, WallMs,
};

#[derive(Debug, PartialEq, Eq)]
pub struct SessionHeader {
    pub session: SessionId,
    pub rev: Seq,
    pub has_turns: bool,
    pub workspace: Option<String>,
    pub last_activity_ms: Option<WallMs>,
}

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
    pub legacy: bool,
}

pub struct SessionPreview {
    pub name: Option<String>,
    pub prompt: Option<String>,
}

pub struct ReopenState {
    pub head: JournalHead,
    pub workspace: Option<String>,
    pub model: Option<ion_wire::ModelRef>,
    /// Last turn's execution scope, even after settlement clears active custody.
    pub last_authority: Option<crate::Authority>,
}

pub(super) fn name(db: &Connection) -> Result<Option<String>, JournalError> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'session_name')",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite)?;
    if !exists {
        return Ok(None);
    }
    let name: Option<String> = db
        .query_row("SELECT name FROM session_name WHERE id = 1", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(sqlite)?;
    if name.as_ref().is_some_and(|name| {
        name.trim().is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control)
    }) {
        return Err(storage("invalid session name"));
    }
    Ok(name)
}

pub struct SqliteHistory {
    db: Connection,
    #[cfg(unix)]
    _reader: super::permissions::unix::Reader,
}

impl SqliteHistory {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        Self::open_bound(path.as_ref(), None)
    }

    pub(super) fn open_bound(
        path: &Path,
        binding: Option<&super::HistoryBinding>,
    ) -> Result<Self, JournalError> {
        let path = super::new_path(path)?;
        let meta = std::fs::symlink_metadata(&path).map_err(storage)?;
        verify_regular(&meta)?;
        #[cfg(unix)]
        let reader = super::permissions::unix::Reader::register(&meta);
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sqlite)?;
        #[cfg(unix)]
        {
            super::permissions::verify_path(&path, &meta)?;
            super::permissions::verify_db(&db)?;
        }
        db.busy_timeout(Duration::from_secs(5)).map_err(sqlite)?;
        let id = session(&db)?;
        if let Some(binding) = binding {
            if id != binding.session {
                return Err(storage("history source changed"));
            }
            #[cfg(unix)]
            if binding.inode != super::permissions::unix::Inode::from(&meta) {
                return Err(storage("history source changed"));
            }
        }
        Ok(Self {
            db,
            #[cfg(unix)]
            _reader: reader,
        })
    }

    pub fn name(&self) -> Result<Option<String>, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        name(&tx)
    }

    pub fn rev(&self) -> Result<Seq, JournalError> {
        rev(&self.db)
    }

    pub fn head(&self) -> Result<JournalHead, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        head(&tx)
    }

    /// One detached cut without folding any turns.
    pub fn header(&self) -> Result<SessionHeader, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        let meta = meta(&tx)?;
        Ok(SessionHeader {
            session: meta.session,
            rev: rev(&tx)?,
            has_turns: uint(meta.last_turn)? != 0,
            workspace: last_binding(&tx, meta.last_turn, meta.format)?.0,
            last_activity_ms: meta.last_activity_ms,
        })
    }

    /// Opening must resolve workspace and model at the same cut as the active turn.
    pub fn reopen_state(&self) -> Result<ReopenState, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        reopen_state(&tx, head(&tx)?)
    }

    pub fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        Ok(page(&self.db, after, limit)?
            .into_iter()
            .map(Record::into_public)
            .collect())
    }

    /// A source identity and immutable prefix witness, read at one SQLite cut.
    pub fn fork_cut(&self, through: Seq) -> Result<ForkCut, JournalError> {
        let tx = self.snapshot()?;
        fork_cut(&tx, through)
    }

    pub(super) fn snapshot(&self) -> Result<Transaction<'_>, JournalError> {
        self.db.unchecked_transaction().map_err(sqlite)
    }

    pub fn lineage(&self) -> Result<Lineage, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        lineage(&tx, &meta(&tx)?)
    }

    /// Hash only immutable historical rows, not the branch-local receipt index.
    pub fn settled_signatures(&self, through: Seq) -> Result<Vec<(Seq, [u8; 32])>, JournalError> {
        let (_, sigs) = prefixes(&self.db, through, true)?;
        Ok(sigs)
    }

    /// Name and first line of human input from the same listed cut.
    pub fn preview(
        &self,
        id: &SessionId,
        at: Seq,
        chars: usize,
    ) -> Result<Option<SessionPreview>, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        if session(&tx)? != *id || rev(&tx)? != at {
            return Ok(None);
        }
        let mut preview = SessionPreview {
            name: name(&tx)?,
            prompt: None,
        };
        let mut stmt = tx.prepare(
            "SELECT body FROM entries WHERE kind IN ('turn_started', 'steer_admitted') ORDER BY seq",
        ).map_err(sqlite)?;
        let mut rows = stmt.query([]).map_err(sqlite)?;
        while let Some(row) = rows.next().map_err(sqlite)? {
            let body = row.get_ref(0).map_err(sqlite)?.as_blob().map_err(storage)?;
            let input = match serde_json::from_slice(body).map_err(storage)? {
                Entry::TurnStarted {
                    input,
                    origin: crate::PromptOrigin::User,
                    ..
                }
                | Entry::SteerAdmitted { input, .. } => input,
                Entry::TurnStarted { .. } => continue,
                _ => return Err(storage("prompt record has the wrong kind")),
            };
            if let Some(line) = input
                .parts
                .iter()
                .filter_map(|p| p.text())
                .find_map(|s| s.trim().lines().next())
            {
                preview.prompt = Some(line.chars().take(chars).collect());
                break;
            }
        }
        Ok(Some(preview))
    }

    pub fn artifact_slice(
        &self,
        id: &ArtifactId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        artifact::slice(&tx, id, offset, len)
    }

    pub fn unfinished_turn(&self) -> Result<Option<Arc<ActiveTurnSummary>>, JournalError> {
        Ok(self.head()?.active)
    }
}

pub(super) fn fork_cut(db: &Connection, through: Seq) -> Result<ForkCut, JournalError> {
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
        root_workspace: root_workspace(db, meta.format)?,
    })
}

pub(super) fn reopen_state(
    db: &Connection,
    head: JournalHead,
) -> Result<ReopenState, JournalError> {
    let model = match head.active.as_deref() {
        Some(a) if !a.is_operator() => a.authority().map(|a| a.model().clone()),
        _ => last_model(db)?,
    };
    let (workspace, last_authority) =
        last_binding(db, super::int(head.next_turn.0 - 1)?, meta(db)?.format)?;
    Ok(ReopenState {
        head,
        workspace,
        model,
        last_authority,
    })
}

fn last_binding(
    db: &Connection,
    turn: i64,
    format: i64,
) -> Result<(Option<String>, Option<crate::Authority>), JournalError> {
    match latest(
        db,
        "SELECT body FROM entries WHERE turn = ?1 AND kind IN ('authority_updated', 'turn_resumed')
         ORDER BY seq DESC LIMIT 1",
        [turn],
    )? {
        Some(Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. }) => {
            Ok((authority.cwd().map(str::to_owned), Some(authority)))
        }
        None => Ok((root_workspace(db, format)?, None)),
        Some(_) => Err(storage("authority record has the wrong kind")),
    }
}

// Legacy journals lack a creation-time binding. Their earliest recorded
// authority is the best available workspace evidence for an empty prefix.
fn root_workspace(db: &Connection, format: i64) -> Result<Option<String>, JournalError> {
    if format == WORKSPACE_FORMAT {
        return db
            .query_row("SELECT root_workspace FROM meta WHERE id = 1", [], |row| {
                row.get(0)
            })
            .map_err(sqlite);
    }
    let query = "SELECT body FROM entries WHERE kind IN ('authority_updated', 'turn_resumed') ORDER BY seq LIMIT 1";
    match latest(db, query, [])? {
        Some(Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. }) => {
            Ok(authority.cwd().map(str::to_owned))
        }
        None => Ok(None),
        Some(_) => Err(storage("authority record has the wrong kind")),
    }
}

// Standalone shell turns do not select a model.
fn last_model(db: &Connection) -> Result<Option<ion_wire::ModelRef>, JournalError> {
    match latest(
        db,
        "SELECT body FROM entries WHERE kind = 'model_selected' OR
         (kind IN ('authority_updated', 'turn_resumed') AND turn =
           (SELECT turn FROM entries WHERE kind = 'turn_started' ORDER BY seq DESC LIMIT 1))
         ORDER BY seq DESC LIMIT 1",
        [],
    )? {
        Some(Entry::ModelSelected { model }) => Ok(Some(model)),
        Some(Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. }) => {
            Ok(Some(authority.model().clone()))
        }
        None => Ok(None),
        Some(_) => Err(storage("model record has the wrong kind")),
    }
}

fn latest(db: &Connection, query: &str, args: impl Params) -> Result<Option<Entry>, JournalError> {
    db.query_row(query, args, |row| row.get::<_, Vec<u8>>(0))
        .optional()
        .map_err(sqlite)?
        .map(|body| serde_json::from_slice(&body))
        .transpose()
        .map_err(storage)
}

struct Meta {
    session: SessionId,
    format: i64,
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
        .map_err(sqlite)?;
    let layout = format & !CONTEXT_ENTRIES;
    if !matches!(layout, WORKSPACE_FORMAT | LINEAGE_FORMAT | LEGACY_FORMAT) {
        return Err(storage(format!("unsupported journal format {format}")));
    }
    Ok(Meta {
        session: SessionId(id),
        format: layout,
        last_turn,
        last_activity_ms: ms.map(uint).transpose()?.map(WallMs),
    })
}

fn lineage(db: &Connection, meta: &Meta) -> Result<Lineage, JournalError> {
    let legacy = meta.format == LEGACY_FORMAT;
    let parent = if legacy {
        None
    } else {
        db.query_row(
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
                root_workspace: root_workspace(db, meta.format)?,
            })
        })
        .transpose()?
    };
    let root = parent
        .as_ref()
        .map_or_else(|| meta.session.clone(), |p| p.root.clone());
    Ok(Lineage {
        root,
        parent,
        legacy,
    })
}

pub(super) fn prefix_digest(db: &Connection, through: Seq) -> Result<[u8; 32], JournalError> {
    prefixes(db, through, false).map(|(digest, _)| digest)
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
        let mut hash = Sha256::new();
        hash.update(state);
        hash.update(seq.to_be_bytes());
        hash.update((kind.len() as u64).to_be_bytes());
        hash.update(kind.as_bytes());
        hash.update((body.len() as u64).to_be_bytes());
        hash.update(body);
        state = hash.finalize().into();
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

pub(super) fn session(db: &Connection) -> Result<SessionId, JournalError> {
    Ok(meta(db)?.session)
}

pub(super) fn rev(db: &Connection) -> Result<Seq, JournalError> {
    db.query_row("SELECT coalesce(max(seq), 0) FROM entries", [], |row| {
        row.get(0)
    })
    .map_err(sqlite)
    .and_then(uint)
    .map(Seq)
}

// The active turn can begin with a delta against an earlier settled turn.
fn model_context(
    tx: &Transaction<'_>,
    after: i64,
    before: i64,
) -> Result<Option<Arc<ion_wire::ModelContext>>, JournalError> {
    let mut stmt = tx.prepare(
        "SELECT seq, body FROM entries WHERE kind = 'model_context' AND seq > ?1 AND seq < ?2 ORDER BY seq DESC"
    ).map_err(sqlite)?;
    let mut rows = stmt.query([after, before]).map_err(sqlite)?;
    let mut changes = Vec::new();
    while let Some(row) = rows.next().map_err(sqlite)? {
        let Entry::ModelContext {
            change: Some(change),
            ..
        } = record(row)?.entry
        else {
            return Err(storage("invalid model context record"));
        };
        let checkpoint = matches!(*change, ion_wire::ContextChange::Checkpoint(_));
        changes.push(*change);
        if checkpoint {
            break;
        }
    }
    let mut ctx = None;
    for change in changes.into_iter().rev() {
        ctx = Some(
            change
                .apply(ctx.as_ref())
                .ok_or_else(|| storage("invalid model context delta"))?,
        );
    }
    Ok(ctx.map(Arc::new))
}

pub(super) fn head(tx: &Transaction<'_>) -> Result<JournalHead, JournalError> {
    let Meta {
        session,
        last_turn,
        last_activity_ms,
        ..
    } = meta(tx)?;
    let rev = rev(tx)?;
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
            "SELECT seq FROM entries WHERE turn = ?1 AND kind IN ('turn_started', 'operator_started')
         AND NOT EXISTS (SELECT 1 FROM entries WHERE turn = ?1 AND kind = 'turn_ended')",
            [last_turn],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(sqlite)?;
    let cut: Option<(i64, Vec<u8>)> = tx.query_row(
        "SELECT seq, body FROM entries WHERE turn IS NULL AND kind = 'compaction' AND seq < ?1 ORDER BY seq DESC LIMIT 1",
        [start.unwrap_or(i64::MAX)], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(sqlite)?;
    head.model_context = model_context(
        tx,
        cut.as_ref().map_or(0, |(seq, _)| *seq),
        start.unwrap_or(i64::MAX),
    )?;
    if let Some((_, cut)) = cut {
        let Entry::Compaction {
            covered_through, ..
        } = serde_json::from_slice(&cut).map_err(storage)?
        else {
            return Err(storage("invalid compaction record"));
        };
        head.covered = covered_through;
    }
    if let Some(start) = start {
        head.rev = Seq(uint(start)?
            .checked_sub(1)
            .ok_or_else(|| storage("invalid turn start revision"))?);
        head.next_turn = TurnId(uint(last_turn)?);
        let mut stmt = tx
            .prepare("SELECT seq, body FROM entries WHERE seq >= ?1 ORDER BY seq")
            .map_err(sqlite)?;
        let mut rows = stmt.query([start]).map_err(sqlite)?;
        while let Some(row) = rows.next().map_err(sqlite)? {
            apply_entry(&mut head, &record(row)?, |seq| boundary(tx, seq))?;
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
        .prepare_cached("SELECT seq, body FROM entries WHERE seq > ?1 ORDER BY seq LIMIT ?2")
        .map_err(sqlite)?;
    read_records(stmt.query(params![after, limit]).map_err(sqlite)?)
}

pub(super) fn visit_turn_output(
    db: &Connection,
    turn: TurnId,
    mut visit: impl FnMut(&Record),
) -> Result<(), JournalError> {
    let Ok(turn) = i64::try_from(turn.0) else {
        return Ok(());
    };
    let mut stmt = db
        .prepare_cached(
            "SELECT seq, body FROM entries
             WHERE turn = ?1 AND kind IN ('assistant_committed', 'turn_ended')
             AND EXISTS (SELECT 1 FROM entries WHERE turn = ?1 AND kind = 'turn_ended')
             ORDER BY seq",
        )
        .map_err(sqlite)?;
    let mut rows = stmt.query([turn]).map_err(sqlite)?;
    while let Some(row) = rows.next().map_err(sqlite)? {
        visit(&record(row)?);
    }
    Ok(())
}

fn read_records(mut rows: Rows<'_>) -> Result<Vec<Record>, JournalError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(sqlite)? {
        out.push(record(row)?);
    }
    Ok(out)
}

pub(super) fn record(row: &rusqlite::Row<'_>) -> Result<Record, JournalError> {
    let seq = Seq(uint(row.get(0).map_err(sqlite)?)?);
    let buf = row.get_ref(1).map_err(sqlite)?.as_blob().map_err(storage)?;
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
    ).optional().map_err(sqlite)?.map(|(seq, turn, input_hash, body)| {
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

pub(super) fn boundary(db: &Connection, seq: Seq) -> Result<bool, JournalError> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM entries WHERE seq = ?1 AND kind = 'turn_ended')",
        [super::int(seq.0)?],
        |row| row.get(0),
    )
    .map_err(sqlite)
}

pub(super) fn verified_head(
    db: &Connection,
    visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    let tx = db.unchecked_transaction().map_err(sqlite)?;
    verified_cut(&tx, visit)
}

pub(super) fn verified_cut(
    db: &Connection,
    visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    fold(db, None, visit)
}

pub(super) enum ForkState {
    Published(JournalHead),
    Pending,
}

/// Classifies a fork destination after a failed publication attempt:
/// fully published for `cut`, still at the pending format, or neither
/// (ambiguous state the caller must preserve for inspection).
pub(super) fn fork_state(
    db: &Connection,
    session: &SessionId,
    cut: &ForkCut,
) -> Result<ForkState, JournalError> {
    // Read raw session/format first: `meta` rejects the pending format.
    let (id, format): (String, i64) = db
        .query_row(
            "SELECT session_id, format_version FROM meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sqlite)?;
    if SessionId(id) != *session {
        return Err(storage("fork destination session does not match"));
    }
    if format == super::FORK_PENDING {
        let pristine: bool = db
            .query_row(
                "SELECT last_turn = 0 AND last_activity_ms IS NULL AND root_workspace IS NULL
                AND NOT EXISTS (SELECT 1 FROM fork_origin)
                AND NOT EXISTS (SELECT 1 FROM entries)
                AND NOT EXISTS (SELECT 1 FROM artifacts)
                AND NOT EXISTS (SELECT 1 FROM artifact_chunks)
             FROM meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .map_err(sqlite)?;
        if !pristine {
            return Err(storage("pending fork contains unexpected data"));
        }
        return Ok(ForkState::Pending);
    }
    if format & !CONTEXT_ENTRIES != WORKSPACE_FORMAT {
        return Err(storage("fork destination is neither published nor pending"));
    }
    let meta = meta(db)?;
    if lineage(db, &meta)?.parent.as_ref() != Some(cut) {
        return Err(storage("fork destination is neither published nor pending"));
    }
    Ok(ForkState::Published(fold(db, None, |_| {})?))
}

/// Verifies a settled prefix of the journal on the same terms as
/// `verified_cut`, without requiring whole-journal meta to match the cut.
pub(super) fn verified_through(db: &Connection, through: Seq) -> Result<JournalHead, JournalError> {
    fold(db, Some(through), |_| {})
}

fn fold(
    db: &Connection,
    through: Option<Seq>,
    mut visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    if db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'trigger' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(sqlite)?
        .is_some()
    {
        return Err(storage("journal contains a trigger"));
    }
    for (table, index, cols) in [
        ("entries", "entries_turn_kind", "turn,kind"),
        ("entries", "sqlite_autoindex_entries_1", "req_key"),
        ("artifacts", "sqlite_autoindex_artifacts_1", "id"),
        (
            "artifact_chunks",
            "sqlite_autoindex_artifact_chunks_1",
            "artifact_id,chunk_idx",
        ),
    ] {
        let valid: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_index_list(?1) WHERE name = ?2 AND partial = 0)
             AND (SELECT group_concat(name) FROM (SELECT name FROM pragma_index_info(?2) ORDER BY seqno)) = ?3",
            params![table, index, cols], |row| row.get(0),
        ).map_err(sqlite)?;
        if !valid {
            return Err(storage(format!("missing or invalid journal index {index}")));
        }
    }
    let meta = meta(db)?;
    let parent = lineage(db, &meta)?.parent;
    let inherited = parent.as_ref().map_or(Seq(0), |p| p.through);
    if let Some(p) = &parent
        && (p.session == meta.session
            || p.root == meta.session
            || p.through > rev(db)?
            || prefix_digest(db, p.through)? != p.digest)
    {
        return Err(storage("invalid fork provenance"));
    }
    let mut head = JournalHead::empty(meta.session);
    let mut spans: HashSet<ArtifactId> = HashSet::new();
    let mut stmt = db
        .prepare(match through {
            Some(_) => "SELECT seq, body, kind, turn, req_key, input_hash FROM entries WHERE seq <= ?1 ORDER BY seq",
            None => "SELECT seq, body, kind, turn, req_key, input_hash FROM entries ORDER BY seq",
        })
        .map_err(sqlite)?;
    let mut rows = match through {
        Some(through) => stmt.query([int(through.0)?]).map_err(sqlite)?,
        None => stmt.query([]).map_err(sqlite)?,
    };
    while let Some(row) = rows.next().map_err(sqlite)? {
        let rec = record(row)?;
        let kind: String = row.get(2).map_err(sqlite)?;
        let turn: Option<i64> = row.get(3).map_err(sqlite)?;
        let key: Option<String> = row.get(4).map_err(sqlite)?;
        let hash: Option<[u8; 32]> = row.get(5).map_err(sqlite)?;
        let expected = if rec.seq <= inherited {
            None
        } else {
            rec.entry
                .admission()
                .map(|(key, kind, input, _)| (key.0.as_str(), input_hash(kind, input)))
        };
        if kind != rec.entry.kind()
            || turn.map(uint).transpose()?.map(TurnId) != rec.entry.turn()
            || key.as_deref() != expected.map(|(key, _)| key)
            || hash != expected.map(|(_, hash)| hash)
        {
            return Err(storage("journal row metadata does not match its entry"));
        }
        if let Entry::ToolResult {
            artifact: Some(span),
            ..
        }
        | Entry::ChildToolObserved {
            artifact: Some(span),
            ..
        } = &rec.entry
        {
            if artifact::metadata(db, &span.id)?.as_ref() != Some(span) {
                return Err(storage(
                    "journal references a missing or mismatched artifact",
                ));
            }
            // Chunk content is part of custody: verify each distinct span
            // once (index, length, and digest) rather than trusting metadata.
            if spans.insert(span.id.clone()) {
                artifact::verify(db, span)?;
            }
        }
        apply_entry(&mut head, &rec, |seq| boundary(db, seq))?;
        if rec.seq == inherited && head.active.is_some() {
            return Err(storage("fork provenance does not end at a settled cut"));
        }
        visit(rec);
    }
    validate_cut(&head)?;
    match through {
        Some(through) if head.rev == through => Ok(head),
        Some(through) => Err(storage(format!(
            "journal prefix ends at {:?}, expected {through:?}",
            head.rev
        ))),
        None => {
            if head.next_turn.0 - 1 != uint(meta.last_turn)?
                || head.last_activity_ms != meta.last_activity_ms
            {
                return Err(storage("journal meta does not match the committed entries"));
            }
            Ok(head)
        }
    }
}
