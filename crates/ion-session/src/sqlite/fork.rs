use std::{collections::HashSet, fs, path::Path};

use rusqlite::{Connection, params};

use super::{
    FORK_PENDING, FORMAT, ForkCut, Lease, SqliteHistory, SqliteJournal, artifact, finish, int,
    new_path, permissions, read, sqlite, storage,
};
use crate::{DelegationOrigin, JournalError, JournalHead, Record, Seq, SessionId};

enum Published {
    Open(SqliteJournal),
    Reconciled(JournalHead),
}

impl SqliteJournal {
    /// Copies an identified settled prefix. Historical inputs retain their
    /// keys in the transcript, but only new admissions own live receipts.
    pub fn fork_journal(
        src: &Path,
        dst: &Path,
        session: SessionId,
        cut: &ForkCut,
    ) -> Result<JournalHead, JournalError> {
        Self::fork_with_commit(src, dst, session, cut, |tx| tx.commit())
    }

    pub(super) fn fork_with_commit(
        src: &Path,
        dst: &Path,
        session: SessionId,
        cut: &ForkCut,
        commit: impl FnOnce(rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<JournalHead, JournalError> {
        let history = SqliteHistory::open(src)?;
        match Self::publish_fork(&history, dst, session, cut, None, |_| {}, commit)? {
            Published::Open(journal) => Ok(journal.head),
            Published::Reconciled(head) => Ok(head),
        }
    }

    /// Publish a child with both origins in the prefix transaction. Keep the
    /// destination lease continuously from creation through the child's run.
    pub fn open_delegated_fork(
        src: &SqliteHistory,
        dst: &Path,
        session: SessionId,
        through: Seq,
        delegation: &DelegationOrigin,
        visit: impl FnMut(Record),
    ) -> Result<Self, JournalError> {
        let cut = src.fork_cut(through)?;
        match Self::publish_fork(src, dst, session, &cut, Some(delegation), visit, |tx| {
            tx.commit()
        })? {
            Published::Open(journal) => Ok(journal),
            // Reconciliation can prove publication, never authorize a new effect.
            Published::Reconciled(_) => Err(JournalError::CommitUncertain(
                "lost delegated fork acknowledgement".into(),
            )),
        }
    }

    fn publish_fork(
        src: &SqliteHistory,
        dst: &Path,
        session: SessionId,
        cut: &ForkCut,
        delegation: Option<&DelegationOrigin>,
        visit: impl FnMut(Record),
        commit: impl FnOnce(rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<Published, JournalError> {
        let through = cut.through;
        if session == cut.session || session == cut.root {
            return Err(storage("fork requires a new session identity"));
        }
        let source = src.snapshot()?;
        if read::fork_cut(&source, through)? != *cut {
            return Err(storage("fork source identity, workspace or prefix changed"));
        }
        // The cut binds identity and body digest; the source prefix must
        // also verify on its own terms (row metadata, artifacts, lineage)
        // so tampering cannot be laundered into a clean child.
        read::verified_through(&source, through)?;
        let dst = new_path(dst)?;
        let (lease, _) = Lease::open(dst, permissions::Open::New)?;
        // A crash before the copy commits must not publish an empty session.
        let mut dest = Self::create(lease, session.clone(), true, FORK_PENDING, None, None)?;
        let copied = (|| -> Result<JournalHead, JournalError> {
            let tx = dest.db.transaction().map_err(sqlite)?;
            let head = copy_prefix(&source, &tx, session.clone(), through)?;
            crate::journal::validate_cut(&head)?;
            if head.rev != through || head.active.is_some() {
                return Err(JournalError::InvalidTransition(format!(
                    "fork cut at {through:?} is not a settled boundary (rev {:?}, active {:?})",
                    head.rev,
                    head.active.as_ref().map(|a| a.turn)
                )));
            }
            tx.execute(
                "INSERT INTO fork_origin (id, parent_session_id, root_session_id, parent_revision, digest)
                 VALUES (1, ?1, ?2, ?3, ?4)",
                params![cut.session.0, cut.root.0, int(through.0)?, cut.digest],
            )
            .map_err(sqlite)?;
            if let Some(origin) = delegation {
                Self::record_delegation(&tx, origin)?;
            }
            // Entries, artifacts, provenance, and publication form one cut.
            tx.execute(
                "UPDATE meta SET last_turn = ?1, last_activity_ms = ?2, format_version = ?3, root_workspace = ?4 WHERE id = 1",
                params![
                    int(head.next_turn.0 - 1)?,
                    head.last_activity_ms.map(|ms| int(ms.0)).transpose()?,
                    FORMAT,
                    cut.root_workspace
                ],
            )
            .map_err(sqlite)?;
            read::save_tip(&tx, through, cut.digest)?;
            // Validate the destination while publication can still roll back.
            let verified = read::verified_cut(&tx, visit)?;
            finish(&mut dest.fenced, commit(tx))?;
            dest.writable()?;
            Ok(verified)
        })();
        match copied {
            Ok(head) => {
                dest.head = head;
                Ok(Published::Open(dest))
            }
            Err(err) => match dest.reconcile(&session, cut) {
                Ok(read::ForkState::Published(head)) => Ok(Published::Reconciled(head)),
                Ok(read::ForkState::Pending) => Err(err),
                Err(other) => {
                    let message = format!(
                        "fork failed: {err}; destination reconciliation also failed: {other}"
                    );
                    if matches!(err, JournalError::CommitUncertain(_) | JournalError::Fenced) {
                        Err(JournalError::CommitUncertain(message))
                    } else {
                        Err(storage(message))
                    }
                }
            },
        }
    }

    fn reconcile(
        mut self,
        session: &SessionId,
        cut: &ForkCut,
    ) -> Result<read::ForkState, JournalError> {
        // A fenced writer may inspect committed state, never its own uncommitted copy.
        let lease = self._lease.as_ref().ok_or(JournalError::Fenced)?;
        lease.verify_lease()?;
        permissions::verify_db(&self.db)?;
        if !self.db.is_autocommit() {
            return Err(storage("fork transaction still active"));
        }
        let tx = self.db.transaction().map_err(sqlite)?;
        let state = read::fork_state(&tx, session, cut)?;
        tx.rollback().map_err(sqlite)?;
        permissions::verify_db(&self.db)?;
        lease.verify_lease()?;
        if matches!(state, read::ForkState::Pending) {
            // Close SQLite before removing sidecars, but keep the leased inode
            // in place until no further cleanup can touch a successor's files.
            self.db.close().map_err(|(_, err)| sqlite(err))?;
            unlink_fork(lease)?;
        }
        Ok(state)
    }
}

fn unlink_fork(lease: &Lease) -> Result<(), JournalError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        lease.verify_lease()?;
        let mut path = lease.path().as_os_str().to_os_string();
        path.push(suffix);
        match fs::remove_file(path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(storage(err)),
            _ => {}
        }
    }
    lease.verify_lease()?;
    fs::remove_file(lease.path()).map_err(storage)
}

fn copy_prefix(
    src: &Connection,
    dst: &Connection,
    session: SessionId,
    through: Seq,
) -> Result<JournalHead, JournalError> {
    let mut head = JournalHead::empty(session);
    let mut copied = HashSet::new();
    let mut select = src
        .prepare("SELECT seq, body, kind, turn FROM entries WHERE seq <= ?1 ORDER BY seq")
        .map_err(sqlite)?;
    let mut rows = select.query([int(through.0)?]).map_err(sqlite)?;
    let mut insert = dst
        .prepare("INSERT INTO entries (seq, kind, turn, body) VALUES (?1, ?2, ?3, ?4)")
        .map_err(sqlite)?;
    while let Some(row) = rows.next().map_err(sqlite)? {
        let rec = read::record(row)?;
        let body = row.get_ref(1).map_err(sqlite)?.as_blob().map_err(storage)?;
        let kind: String = row.get(2).map_err(sqlite)?;
        let turn: Option<i64> = row.get(3).map_err(sqlite)?;
        let expected = rec.entry.turn().map(|turn| int(turn.0)).transpose()?;
        if kind != rec.entry.kind() || turn != expected {
            return Err(storage("fork source row metadata does not match its entry"));
        }
        insert
            .execute(params![int(rec.seq.0)?, kind, turn, body])
            .map_err(sqlite)?;
        crate::journal::apply_entry(&mut head, &rec, |seq| read::boundary(dst, seq))?;
        let Some(span) = rec.entry.artifact() else {
            continue;
        };
        if copied.insert(span.id.clone()) {
            artifact::copy(src, dst, span)?;
        }
        if artifact::metadata(dst, &span.id)?.as_ref() != Some(span) {
            return Err(storage("fork references a missing or mismatched artifact"));
        }
    }
    Ok(head)
}
