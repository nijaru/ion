mod lineage;
pub use lineage::{ForkCut, Lineage};
pub(super) use lineage::{extend, fork_cut, save_tip, tip};
use lineage::{lineage, prefix_digest};
mod verify;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
pub(super) use verify::{ForkState, fork_state, verified_cut, verified_head, verified_through};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Rows, Transaction, params};

use super::{FORMAT, artifact, int, permissions::verify_regular, sqlite, uint};
use crate::journal::{apply_entry, storage, validate_cut};
use crate::{
    ActiveTurnSummary, ArtifactId, DelegationOrigin, Entry, JournalError, JournalHead, KeyReceipt,
    OccurrenceId, Record, RequestKey, Seq, SessionId, TurnId, WallMs,
};

#[derive(Debug, PartialEq, Eq)]
pub struct SessionHeader {
    pub session: SessionId,
    pub rev: Seq,
    pub has_turns: bool,
    pub workspace: Option<String>,
    pub last_activity_ms: Option<WallMs>,
    pub delegation: Option<DelegationOrigin>,
}

/// Discovery can identify a journal that must not be opened. Its workspace
/// and activity are hints for reporting a blocked selection, not authority.
pub struct SessionListing {
    pub session: SessionId,
    pub workspace: Option<String>,
    pub last_activity_ms: Option<WallMs>,
    pub delegated: bool,
    pub visible: bool,
    pub revision: Result<(Seq, [u8; 32]), JournalError>,
}

pub struct SessionPreview {
    pub name: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Clone)]
pub struct ReopenState {
    pub digest: [u8; 32],
    pub head: JournalHead,
    pub workspace: Option<String>,
    pub model: Option<ion_ai::ModelRef>,
    pub destination: Option<crate::Destinations>,
    /// Last turn's execution scope, even after settlement clears active custody.
    pub last_authority: Option<crate::Authority>,
    pub delegation: Option<DelegationOrigin>,
}

/// The journal facts used to select a runtime, not authority to resume a turn.
/// A copy can have the same session and revision but a different binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReopenIdentity {
    pub digest: [u8; 32],
    pub session: SessionId,
    pub rev: Seq,
    pub workspace: Option<String>,
    pub model: Option<ion_ai::ModelRef>,
    pub destination: Option<crate::Destinations>,
    pub agent: Option<Arc<crate::AgentBinding>>,
    pub cut: ReopenCut,
    pub delegation: Option<DelegationOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReopenCut {
    Idle,
    Operator,
    Model,
}

impl ReopenState {
    pub fn identity(&self) -> ReopenIdentity {
        ReopenIdentity {
            session: self.head.session.clone(),
            rev: self.head.rev,
            digest: self.digest,
            workspace: self.workspace.clone(),
            model: self.model.clone(),
            destination: self.destination.clone(),
            agent: self.head.agent.clone(),
            cut: match self.head.active.as_deref() {
                None => ReopenCut::Idle,
                Some(active) if active.is_operator() => ReopenCut::Operator,
                Some(_) => ReopenCut::Model,
            },
            delegation: self.delegation.clone(),
        }
    }
}

pub(super) fn delegation(
    db: &Connection,
    session: &SessionId,
) -> Result<Option<DelegationOrigin>, JournalError> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'delegation_origin')",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite)?;
    if !exists {
        return Ok(None);
    }
    db.query_row(
        "SELECT parent_session_id, parent_seq, parent_idx FROM delegation_origin WHERE id = 1",
        [],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        },
    )
    .optional()
    .map_err(sqlite)?
    .map(|(parent, seq, idx)| {
        if parent.is_empty() || parent == session.0 {
            return Err(storage("invalid delegation parent session"));
        }
        let seq = Seq(uint(seq)?);
        let idx = u16::try_from(idx).map_err(|_| storage("invalid delegation occurrence"))?;
        Ok(DelegationOrigin {
            parent: SessionId(parent),
            occurrence: OccurrenceId { seq, idx },
        })
    })
    .transpose()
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

    /// Pin the same file used for detached selection, without retaining a reader
    /// or a transaction while the host constructs the runtime.
    pub fn select(path: &Path) -> Result<(super::HistoryBinding, ReopenState), JournalError> {
        let path = super::new_path(path)?;
        let history = Self::open(&path)?;
        let state = history.reopen_state()?;
        let binding = super::HistoryBinding {
            path,
            session: state.head.session.clone(),
            #[cfg(unix)]
            inode: history._reader.inode(),
        };
        Ok((binding, state))
    }

    /// Best-effort identity check for session discovery. Never wait for a
    /// busy journal or load turn data to decide whether an ID is unique.
    pub fn try_session_id(path: &Path) -> Result<SessionId, JournalError> {
        Self::open_with(path, None, Duration::ZERO).map(|(_, id)| id)
    }

    /// Read immutable identity and origin for discovery without waiting for
    /// a busy journal or loading turn data.
    pub fn try_identity(
        path: &Path,
    ) -> Result<(SessionId, Option<DelegationOrigin>), JournalError> {
        let (history, id) = Self::open_with(path, None, Duration::ZERO)?;
        let origin = delegation(&history.db, &id)?;
        Ok((id, origin))
    }

    pub(super) fn open_bound(
        path: &Path,
        binding: Option<&super::HistoryBinding>,
    ) -> Result<Self, JournalError> {
        Self::open_with(path, binding, Duration::from_secs(5)).map(|(history, _)| history)
    }

    fn open_with(
        path: &Path,
        binding: Option<&super::HistoryBinding>,
        timeout: Duration,
    ) -> Result<(Self, SessionId), JournalError> {
        let history = Self::connect(path, binding, timeout)?;
        let id = session(&history.db)?;
        if binding.is_some_and(|binding| id != binding.session) {
            return Err(storage("history source changed"));
        }
        Ok((history, id))
    }

    fn connect(
        path: &Path,
        binding: Option<&super::HistoryBinding>,
        timeout: Duration,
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
            if binding.is_some_and(|b| b.inode != super::permissions::unix::Inode::from(&meta)) {
                return Err(storage("history source changed"));
            }
        }
        #[cfg(not(unix))]
        let _ = binding;
        db.busy_timeout(timeout).map_err(sqlite)?;
        Ok(Self {
            db,
            #[cfg(unix)]
            _reader: reader,
        })
    }

    /// Invalidate derived listings when the supported journal format changes.
    pub const FORMAT: i64 = FORMAT;

    /// Read visibility and ordering at one cut. Recognizable but incompatible
    /// journals can block automatic continuation without yielding a history.
    /// `None` means no recognizable journal, not a failed or busy read.
    /// Like other directory probes, never wait on a busy journal.
    pub fn discover(path: &Path) -> Result<Option<SessionListing>, JournalError> {
        let history = Self::connect(path, None, Duration::ZERO)?;
        let tx = history.snapshot()?;
        let (meta, format) = match raw_meta(&tx) {
            Ok(meta) => meta,
            // A lock says nothing about the schema.
            Err(err @ JournalError::Busy(_)) => return Err(err),
            Err(err) => {
                // Classify on this same SQLite snapshot. Opening another file
                // descriptor to sniff the header can release POSIX locks.
                let recognizable = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('meta') WHERE name = 'session_id')
                         OR EXISTS(SELECT 1 FROM sqlite_schema WHERE name IN ('fork_origin', 'delegation_origin'))",
                    [],
                    |r| r.get::<_, bool>(0),
                );
                match recognizable {
                    Ok(false) => return Ok(None),
                    Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
                        return Ok(None);
                    }
                    _ => return Err(err),
                }
            }
        };
        // The last recorded workspace can differ from the original one. If
        // we cannot decode that binding, the root is only a refusal hint.
        let (revision, workspace) = match meta.location(&tx) {
            Ok((seq, cwd)) => (Ok(seq), cwd),
            Err(err) => (Err(err), root_workspace(&tx)?),
        };
        let origin = delegation(&tx, &meta.session);
        let visible = match meta.last_turn {
            0 => name(&tx).map(|name| name.is_some()),
            turn => uint(turn).map(|_| true),
        };
        Ok(Some(SessionListing {
            session: meta.session,
            workspace,
            last_activity_ms: meta.last_activity_ms,
            delegated: matches!(origin, Ok(Some(_))),
            visible: !matches!(visible, Ok(false)),
            revision: check_format(format)
                .and(origin)
                .and(visible)
                .and(revision)
                .and_then(|at| Ok((at, tip(&tx, at)?))),
        }))
    }

    pub fn name(&self) -> Result<Option<String>, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        name(&tx)
    }

    pub fn rev(&self) -> Result<Seq, JournalError> {
        rev(&self.db)
    }

    /// An append preserves a parked editor's history. An in-place restore
    /// from a different branch can preserve the inode and session ID too.
    pub fn contains_prefix(&self, through: Seq, digest: [u8; 32]) -> Result<bool, JournalError> {
        let tx = self.snapshot()?;
        Ok(through <= rev(&tx)? && tip(&tx, through)? == digest)
    }

    pub fn head(&self) -> Result<JournalHead, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        head(&tx)
    }

    /// One detached cut without folding any turns.
    pub fn header(&self) -> Result<SessionHeader, JournalError> {
        let tx = self.db.unchecked_transaction().map_err(sqlite)?;
        let meta = meta(&tx)?;
        let (rev, workspace) = meta.location(&tx)?;
        let delegation = delegation(&tx, &meta.session)?;
        Ok(SessionHeader {
            session: meta.session,
            rev,
            has_turns: uint(meta.last_turn)? != 0,
            workspace,
            last_activity_ms: meta.last_activity_ms,
            delegation,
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

    pub(super) fn snapshot(&self) -> Result<Transaction<'_>, JournalError> {
        self.db.unchecked_transaction().map_err(sqlite)
    }

    /// Name and first line of human input at a listed cut, without waiting
    /// for a busy journal or reading the identity before the snapshot.
    pub fn try_preview(
        path: &Path,
        id: &SessionId,
        at: Seq,
        digest: [u8; 32],
        chars: usize,
    ) -> Result<Option<SessionPreview>, JournalError> {
        let history = Self::connect(path, None, Duration::ZERO)?;
        let tx = history.snapshot()?;
        if session(&tx)? != *id || rev(&tx)? != at || tip(&tx, at)? != digest {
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
                    origin: crate::PromptOrigin::User(_),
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

    /// Test visible conversation text at a listed cut without waiting on a
    /// busy journal. The predicate can accumulate matches across messages.
    pub fn any_message(
        path: &Path,
        id: &SessionId,
        at: Seq,
        digest: [u8; 32],
        cancelled: impl Fn() -> bool,
        mut matches: impl FnMut(&str) -> bool,
    ) -> Result<bool, JournalError> {
        let history = Self::connect(path, None, Duration::ZERO)?;
        let mut after = 0;
        // Bound each snapshot even across long runs of tool records. Skip
        // their payloads in SQLite and decode only one message at a time.
        while after < at.0 && !cancelled() {
            let tx = history.snapshot()?;
            if session(&tx)? != *id || rev(&tx)? != at || (after == 0 && tip(&tx, at)? != digest) {
                return Ok(false);
            }
            let end = (after + 256).min(at.0);
            let mut stmt = tx.prepare_cached(
                "SELECT seq, body FROM entries WHERE seq > ?1 AND seq <= ?2
                 AND kind IN ('turn_started', 'steer_admitted', 'assistant_committed') ORDER BY seq",
            ).map_err(sqlite)?;
            let mut rows = stmt.query([int(after)?, int(end)?]).map_err(sqlite)?;
            while let Some(row) = rows.next().map_err(sqlite)? {
                if cancelled() {
                    return Ok(false);
                }
                let message = match record(row)?.entry {
                    Entry::TurnStarted {
                        input,
                        origin: crate::PromptOrigin::User(_),
                        ..
                    }
                    | Entry::SteerAdmitted { input, .. } => input,
                    Entry::AssistantCommitted { msg, .. } => msg,
                    _ => continue,
                };
                if matches(&message.text()) {
                    return Ok(true);
                }
            }
            after = end;
        }
        Ok(false)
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

pub(super) fn reopen_state(
    db: &Connection,
    head: JournalHead,
) -> Result<ReopenState, JournalError> {
    let delegation = delegation(db, &head.session)?;
    let digest = tip(db, head.rev)?;
    // A crash can leave a published fork before its first child admission.
    // Parent history must never count as a saved child selection.
    if delegation.is_some()
        && lineage(db, &meta(db)?)?
            .parent
            .is_some_and(|p| p.through == head.rev)
    {
        return Ok(ReopenState {
            digest,
            head,
            workspace: None,
            model: None,
            destination: None,
            last_authority: None,
            delegation,
        });
    }
    let (model, destination) = match head.active.as_deref() {
        Some(a) if !a.is_operator() => a
            .authority()
            .map_or((None, None), |a| (Some(a.model().clone()), a.destination())),
        _ => last_model(db, head.rev)?,
    };
    let (workspace, last_authority) =
        last_binding(db, super::int(head.next_turn.0 - 1)?, head.rev)?;
    Ok(ReopenState {
        digest,
        head,
        workspace,
        model,
        destination,
        last_authority,
        delegation,
    })
}

fn last_binding(
    db: &Connection,
    turn: i64,
    through: Seq,
) -> Result<(Option<String>, Option<crate::Authority>), JournalError> {
    match latest(
        db,
        "SELECT body FROM entries WHERE turn = ?1 AND seq <= ?2 AND kind IN ('authority_updated', 'turn_resumed')
         ORDER BY seq DESC LIMIT 1",
        [turn, int(through.0)?],
    )? {
        Some(Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. }) => {
            Ok((authority.cwd().map(str::to_owned), Some(authority)))
        }
        None => Ok((root_workspace(db)?, None)),
        Some(_) => Err(storage("authority record has the wrong kind")),
    }
}

fn root_workspace(db: &Connection) -> Result<Option<String>, JournalError> {
    db.query_row("SELECT root_workspace FROM meta WHERE id = 1", [], |row| {
        row.get(0)
    })
    .map_err(sqlite)
}

// Standalone shell turns do not select a model.
type SavedModel = (Option<ion_ai::ModelRef>, Option<crate::Destinations>);

fn last_model(db: &Connection, through: Seq) -> Result<SavedModel, JournalError> {
    match latest(
        db,
        "SELECT body FROM entries WHERE seq <= ?1 AND (kind = 'model_selected' OR
         (kind IN ('authority_updated', 'turn_resumed') AND turn =
           (SELECT turn FROM entries WHERE seq <= ?1 AND kind = 'turn_started' ORDER BY seq DESC LIMIT 1)))
         ORDER BY seq DESC LIMIT 1",
        [int(through.0)?],
    )? {
        Some(Entry::ModelSelected { model, destination, .. }) => Ok((Some(model), destination)),
        Some(Entry::AuthorityUpdated { authority, .. } | Entry::TurnResumed { authority, .. }) => {
            Ok((Some(authority.model().clone()), authority.destination()))
        }
        None => Ok((None, None)),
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
    last_turn: i64,
    last_activity_ms: Option<WallMs>,
}

impl Meta {
    fn location(&self, db: &Connection) -> Result<(Seq, Option<String>), JournalError> {
        let rev = rev(db)?;
        Ok((rev, last_binding(db, self.last_turn, rev)?.0))
    }
}

fn check_format(format: i64) -> Result<(), JournalError> {
    if format != FORMAT {
        return Err(storage(format!("unsupported journal format {format}")));
    }
    Ok(())
}

fn meta(db: &Connection) -> Result<Meta, JournalError> {
    let (meta, format) = raw_meta(db)?;
    check_format(format)?;
    Ok(meta)
}

fn raw_meta(db: &Connection) -> Result<(Meta, i64), JournalError> {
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
    Ok((
        Meta {
            session: SessionId(id),
            last_turn,
            last_activity_ms: ms.map(uint).transpose()?.map(WallMs),
        },
        format,
    ))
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
) -> Result<Option<Arc<ion_ai::ModelContext>>, JournalError> {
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
        let checkpoint = matches!(*change, ion_ai::ContextChange::Checkpoint(_));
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

// Detached reads only fold the active turn. Seed its predecessor's binding
// without decoding any prompt contents or streaming progress.
fn last_agent(
    tx: &Transaction<'_>,
    turn: i64,
    owner: &SessionId,
) -> Result<Option<Arc<crate::AgentBinding>>, JournalError> {
    // Skip operators and rejected loads by indexed entry kind. A setup failure
    // after steering can still have a confirmed peer prompt in the same turn.
    let Some(turn) = tx
        .query_row(
            "SELECT turn FROM entries WHERE turn <= ?1
         AND kind IN ('agent_prompt', 'assistant_committed', 'model_aborted')
         ORDER BY turn DESC LIMIT 1",
            [turn],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(sqlite)?
    else {
        return Ok(None);
    };
    let Some(Entry::AgentPrompt {
        binding: Some(binding),
        ..
    }) = latest(
        tx,
        "SELECT body FROM entries WHERE turn = ?1 AND kind IN ('agent_prompt', 'agent_interrupted', 'model_aborted') ORDER BY seq DESC LIMIT 1",
        [turn],
    )?
    else {
        return Ok(None);
    };
    if binding.owner != *owner
        || !matches!(
            latest(
                tx,
                "SELECT body FROM entries WHERE turn = ?1 AND kind IN ('turn_ended', 'agent_setup_failed') ORDER BY seq LIMIT 1",
                [turn]
            )?,
            Some(
                Entry::AgentSetupFailed { .. }
                    | Entry::TurnEnded {
                        outcome: crate::TurnOutcome::Completed | crate::TurnOutcome::Stopped,
                        ..
                    }
            )
        )
    {
        return Ok(None);
    }
    let mut stmt = tx
        .prepare(
            "SELECT seq, body FROM entries WHERE kind = 'model_selected' AND seq >
         (SELECT seq FROM entries WHERE turn = ?1 AND kind = 'turn_ended')",
        )
        .map_err(sqlite)?;
    let mut rows = stmt.query([turn]).map_err(sqlite)?;
    while let Some(row) = rows.next().map_err(sqlite)? {
        if !matches!(record(row)?.entry, Entry::ModelSelected { model, peer_id: Some(id), .. } if model.provider == binding.provider && id == binding.peer_id)
        {
            return Ok(None);
        }
    }
    Ok(Some(Arc::new(binding)))
}

pub(super) fn head(tx: &Transaction<'_>) -> Result<JournalHead, JournalError> {
    let meta = meta(tx)?;
    // Delegated workers inherit history, never the parent's mutable snapshot.
    let reset = if delegation(tx, &meta.session)?.is_some() {
        lineage(tx, &meta)?.parent.map_or(Seq(0), |cut| cut.through)
    } else {
        Seq(0)
    };
    let Meta {
        session,
        last_turn,
        last_activity_ms,
    } = meta;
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
    // A snapshot replaces the entire map, including when it is empty. The
    // active suffix below folds its own updates on top of this settled base.
    if let Some(entry) = latest(
        tx,
        "SELECT body FROM entries WHERE seq > ?1 AND seq < ?2
         AND kind IN ('tool_result', 'final_reply')
         AND json_type(CAST(body AS TEXT), '$.scratch') = 'object'
         ORDER BY seq DESC LIMIT 1",
        params![int(reset.0)?, start.unwrap_or(i64::MAX)],
    )? {
        head.scratch = entry
            .scratch_update()?
            .ok_or_else(|| storage("missing scratchpad snapshot"))?
            .clone();
    }
    head.agent = last_agent(tx, last_turn - i64::from(start.is_some()), &head.session)?;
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
             WHERE turn = ?1 AND (
                 kind IN ('assistant_committed', 'agent_setup_failed', 'agent_interrupted', 'model_aborted', 'final_reply', 'turn_ended', 'operator_started')
                 OR (kind = 'tool_result' AND EXISTS (SELECT 1 FROM entries WHERE turn = ?1 AND kind = 'operator_started'))
             )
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
