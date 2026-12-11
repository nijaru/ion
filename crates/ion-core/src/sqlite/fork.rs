use std::{collections::HashSet, fs, path::Path};

use rusqlite::{Connection, params};

use super::{
    FORK_PENDING, FORMAT, ForkCut, Lease, SqliteHistory, SqliteJournal, artifact, finish, int,
    new_path, permissions, read, sqlite, storage,
};
use crate::{Entry, JournalError, JournalHead, Seq, SessionId};

impl SqliteJournal {
    /// Copies an identified settled prefix. Historical inputs retain their
    /// keys in the transcript, but only new admissions own live receipts.
    pub fn fork_journal(
        src: &Path,
        dst: &Path,
        session: SessionId,
        cut: &ForkCut,
    ) -> Result<JournalHead, JournalError> {
        let through = cut.through;
        if session == cut.session || session == cut.root {
            return Err(storage("fork requires a new session identity"));
        }
        let src = SqliteHistory::open(src)?;
        let source = src.snapshot()?;
        if read::fork_cut(&source, through)? != *cut {
            return Err(storage("fork source identity, workspace or prefix changed"));
        }
        // The cut binds identity and body digest; the source prefix must
        // also verify on its own terms (row metadata, artifacts, lineage)
        // so tampering cannot be laundered into a clean child.
        read::verified_through(&source, through)?;
        let dst = new_path(dst)?;
        let (lease, _) = Lease::open(dst.clone(), permissions::Open::New)?;
        // A crash before the copy commits must not publish an empty session.
        let mut dest = Self::create(lease, session.clone(), true, FORK_PENDING, None)?;
        let mut publishing = false;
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
            // Validate the destination while publication can still roll back.
            let verified = read::verified_cut(&tx, |_| {})?;
            publishing = true;
            finish(&mut dest.fenced, tx.commit())?;
            dest.writable()?;
            Ok(verified)
        })();
        // After a publication attempt, a lost acknowledgment is not
        // evidence that the commit failed: reconcile against the
        // destination itself. Published forks report success, pending
        // forks still under our lease are reclaimed, anything else is
        // preserved for inspection.
        if copied.is_err() && publishing {
            // Reconciliation errors are attached, not swallowed: the
            // operator needs to know whether the destination was merely
            // pending or unreadable.
            let dest_err = copied.as_ref().unwrap_err();
            let state = SqliteHistory::open(&dst).and_then(|history| {
                history
                    .snapshot()
                    .and_then(|snap| read::fork_state(&snap, &session, cut))
            });
            match state {
                Ok(read::ForkState::Published(head)) => return Ok(head),
                Ok(read::ForkState::Pending)
                    if dest
                        ._lease
                        .as_ref()
                        .is_some_and(|lease| lease.verify_lease().is_ok()) =>
                {
                    drop(dest);
                    unlink_fork(&dst);
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(JournalError::Storage(format!(
                        "fork publication failed: {dest_err}; destination reconciliation also failed: {err}"
                    )));
                }
            }
            return copied;
        }
        if copied.is_err() && !publishing && dest.writable().is_ok() {
            // Never unlink a replacement path after relinquishing the lease.
            unlink_fork(&dst);
        }
        copied
    }
}

fn unlink_fork(dst: &Path) {
    let base = dst.as_os_str().to_os_string();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut path = base.clone();
        path.push(suffix);
        let _ = fs::remove_file(Path::new(&path));
    }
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
        let span = match &rec.entry {
            Entry::ToolResult {
                artifact: Some(span),
                ..
            }
            | Entry::ChildToolObserved {
                artifact: Some(span),
                ..
            } => span,
            _ => continue,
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
