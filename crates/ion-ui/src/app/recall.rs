//! Editor recall is local to the workspace, not part of the conversation.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use ion_tui::composer::HistoryEntry;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params};
use tokio::sync::mpsc;

use super::{Composer, TuiApp};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

enum Change {
    Add(HistoryEntry),
    Clear,
}

struct Workspace {
    dir: PathBuf,
    cwd: PathBuf,
    db: Option<Connection>,
}

impl Workspace {
    fn new(dir: PathBuf, cwd: PathBuf) -> Self {
        Self { dir, cwd, db: None }
    }

    fn open(&self) -> Result<Connection> {
        ion_session::sqlite::create_private_dir_all(&self.dir)?;
        // macOS temp directories can have a symlinked /var ancestor.
        let path = self.dir.canonicalize()?.join("history.db");
        if !path.try_exists()? {
            let file = tempfile::NamedTempFile::new_in(&self.dir)?;
            if let Err(err) = file.persist_noclobber(&path)
                && err.error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(err.error.into());
            }
        }
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        const TIMEOUT: Duration = Duration::from_secs(5);
        db.busy_timeout(TIMEOUT)?;
        // Two first openers can both hold a read lock. SQLite skips the busy
        // handler when upgrading it would deadlock. Retry only the mode change,
        // outside any transaction, after the statement releases its lock.
        let start = Instant::now();
        let mode: String = loop {
            match db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0)) {
                Err(err)
                    if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                        && start.elapsed() < TIMEOUT =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                result => break result?,
            }
        };
        if !mode.eq_ignore_ascii_case("wal") {
            return Err("SQLite did not enable WAL for input history".into());
        }
        db.pragma_update(None, "synchronous", "FULL")?;
        // IF NOT EXISTS is read-only on an initialized database. Defer
        // the writer lock so recall can read the last committed WAL snapshot
        // while another session is saving input.
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS inputs (
            id INTEGER PRIMARY KEY, workspace BLOB NOT NULL, literal INTEGER NOT NULL, text TEXT NOT NULL
        ); CREATE INDEX IF NOT EXISTS recent ON inputs(workspace,id);")?;
        tx.commit()?;
        Ok(db)
    }

    fn connection(&mut self) -> Result<(&mut Connection, &[u8])> {
        let db = match self.db {
            Some(ref mut db) => db,
            None => self.db.insert(self.open()?),
        };
        Ok((db, self.cwd.as_os_str().as_encoded_bytes()))
    }

    fn load(&mut self) -> Result<Vec<(String, bool)>> {
        if self.db.is_none() && !self.dir.join("history.db").try_exists()? {
            return Ok(vec![]);
        }
        let (db, key) = self.connection()?;
        let mut query = db.prepare(
            "SELECT text, literal FROM inputs WHERE workspace=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut entries = Vec::new();
        let mut rows = query.query(params![key, Composer::HISTORY_LIMIT as i64])?;
        while let Some(row) = rows.next()? {
            let text = row.get_ref(0)?.as_str()?;
            entries.push((text.to_owned(), row.get(1)?));
        }
        Ok(entries)
    }

    fn apply(&mut self, change: Change) -> Result<()> {
        let (db, key) = self.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match change {
            Change::Clear => {
                tx.execute("DELETE FROM inputs WHERE workspace=?1", [key])?;
            }
            Change::Add(entry) => {
                let text = entry.text();
                let literal = entry.literal();
                tx.execute(
                    "DELETE FROM inputs WHERE workspace=?1 AND literal=?2 AND text=?3",
                    params![key, literal, text],
                )?;
                tx.execute(
                    "INSERT INTO inputs(workspace,literal,text) VALUES (?1,?2,?3)",
                    params![key, literal, text],
                )?;
                // Keep the newest contiguous suffix, including after concurrent submissions.
                tx.execute(
                    "DELETE FROM inputs WHERE id IN (
                SELECT id FROM (SELECT id, row_number() OVER recent AS n
                    FROM inputs WHERE workspace=?1 WINDOW recent AS (ORDER BY id DESC))
                WHERE n>?2)",
                    params![key, Composer::HISTORY_LIMIT as i64],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) struct Store {
    send: mpsc::Sender<Change>,
    notices: mpsc::UnboundedReceiver<std::result::Result<(), &'static str>>,
    worker: tokio::task::JoinHandle<()>,
}

impl Store {
    fn start(mut workspace: Workspace) -> Self {
        let (send, mut changes) = mpsc::channel(16);
        let (report, notices) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            while let Some(change) = changes.recv().await {
                let clear = matches!(change, Change::Clear);
                let Ok((next, result)) = tokio::task::spawn_blocking(move || {
                    let result = workspace.apply(change);
                    (workspace, result)
                })
                .await
                else {
                    let _ = report.send(Err("Input history worker stopped"));
                    return;
                };
                workspace = next;
                let notice = match (clear, result) {
                    (false, Ok(())) => continue,
                    (true, Ok(())) => Ok(()),
                    (true, _) => Err("Could not clear saved input history"),
                    (false, _) => Err("Could not save input history"),
                };
                let _ = report.send(notice);
            }
            // Closing the final WAL connection may checkpoint the database.
            let _ = tokio::task::spawn_blocking(move || drop(workspace)).await;
        });
        Self {
            send,
            notices,
            worker,
        }
    }

    pub(super) async fn finish(self) {
        drop(self.send);
        let _ = self.worker.await;
    }
}

impl TuiApp {
    pub(super) async fn sync_input_history(
        &mut self,
        host: &impl super::TuiHost,
    ) -> std::result::Result<(), &'static str> {
        let Some(settings) = &self.session.snapshot.settings else {
            return Ok(());
        };
        let Some(dir) = host
            .input_history_dir()
            .filter(|_| !self.session.snapshot.ephemeral)
        else {
            if let Some(store) = self.session.recall.take() {
                // Finish only writes accepted under the previous setting.
                self.session.recall_through = Some(self.session.transcript.rev());
                store.finish().await;
            }
            return Ok(());
        };
        // Reload keeps the session's workspace and history directory.
        if self.session.recall.is_some() {
            return Ok(());
        }
        let mut workspace = Workspace::new(dir, settings.cwd.clone());
        // Only a successful load installs a writer. Otherwise /reload must
        // retry the read, without backfilling input from the failed interval.
        let Ok(Ok((workspace, entries))) = tokio::task::spawn_blocking(move || {
            workspace.load().map(|entries| (workspace, entries))
        })
        .await
        else {
            return Err("Could not load input history · In memory only · Retry /reload");
        };
        self.session.recall = Some(Store::start(workspace));
        // A reload can enable persistence mid-session. Keep newer in-memory
        // entries ahead of saved ones without writing either set back.
        for (text, literal) in entries.into_iter().rev() {
            self.ui.composer.replay_input(text, literal);
        }
        Ok(())
    }

    pub(super) fn poll_input_history(&mut self) {
        if let Some(store) = &mut self.session.recall {
            while let Ok(msg) = store.notices.try_recv() {
                match msg {
                    Ok(()) => self.ui.status = Some("Input history cleared".into()),
                    Err(err) => self.session.warning = Some(err.into()),
                }
                self.session.scheduler.immediate();
            }
        }
    }

    pub(super) fn remember_input(&mut self, text: String, prompt: bool) {
        let stored = if prompt {
            self.ui.composer.remember_prompt(text)
        } else {
            self.ui.composer.remember(text)
        };
        if stored.is_ok()
            && let Some(store) = &self.session.recall
            && let Some(entry) = self.ui.composer.history().next()
            && store.send.try_send(Change::Add(entry.clone())).is_err()
        {
            self.session.warning = Some("Could not queue input history".into());
        }
    }

    pub(super) fn clear_input_history(&mut self) {
        // Pending transcript pages predate the clear, even if read later.
        self.session.recall_through = Some(self.session.transcript.rev());
        self.ui.composer.clear_history();
        self.ui.status = Some(
            match &self.session.recall {
                None => "Input history cleared in memory",
                Some(store) if store.send.try_send(Change::Clear).is_ok() => {
                    "Clearing input history…"
                }
                Some(_) => {
                    self.session.warning = Some("Could not clear saved input history".into());
                    return;
                }
            }
            .into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(text: String, literal: bool) -> Change {
        let mut editor = Composer::default();
        if literal {
            editor.remember_prompt(text).unwrap();
        } else {
            editor.remember(text).unwrap();
        }
        Change::Add(editor.history().next().unwrap().clone())
    }

    #[test]
    fn history_is_scoped_and_preserves_command_identity() {
        let home = tempfile::tempdir().unwrap();
        let mut a = Workspace::new(home.path().join("inputs"), "/a".into());
        let mut b = Workspace::new(a.dir.clone(), "/b".into());
        assert!(a.load().unwrap().is_empty());
        assert!(!a.dir.exists());
        a.apply(add("/settings".into(), true)).unwrap();
        b.apply(add("other".into(), false)).unwrap();
        a.apply(add("/settings".into(), false)).unwrap();
        a.apply(add("/settings".into(), true)).unwrap();
        assert_eq!(
            a.load().unwrap(),
            vec![("/settings".into(), true), ("/settings".into(), false)]
        );
        a.apply(Change::Clear).unwrap();
        assert!(a.load().unwrap().is_empty());
        assert_eq!(b.load().unwrap(), vec![("other".into(), false)]);
    }

    #[test]
    fn opening_recall_reads_the_committed_snapshot_during_a_write() {
        let home = tempfile::tempdir().unwrap();
        let mut writer = Workspace::new(home.path().join("inputs"), "/a".into());
        let mut reader = Workspace::new(writer.dir.clone(), writer.cwd.clone());
        writer.apply(add("committed".into(), false)).unwrap();
        let (db, _) = writer.connection().unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE inputs SET text='pending'", []).unwrap();
        assert_eq!(reader.load().unwrap(), [("committed".into(), false)]);
        tx.commit().unwrap();
        assert_eq!(reader.load().unwrap(), [("pending".into(), false)]);
    }

    #[test]
    fn addition_waits_for_a_competing_writer() {
        let home = tempfile::tempdir().unwrap();
        let mut history = Workspace::new(home.path().join("inputs"), "/a".into());
        let mut peer = history.open().unwrap();
        let (db, _) = history.connection().unwrap();
        let settings = db.query_row(
            "SELECT journal_mode, synchronous, timeout FROM pragma_journal_mode, pragma_synchronous, pragma_busy_timeout",
            [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
        ).unwrap();
        assert_eq!(settings, ("wal".into(), 2, 5000));
        let lock = peer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let (started, ready) = std::sync::mpsc::sync_channel(0);
        let (done, pending) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let writer = &mut history;
            scope.spawn(move || {
                let change = add("pending".into(), false);
                started.send(()).unwrap();
                done.send(writer.apply(change)).unwrap();
            });
            ready.recv().unwrap();
            assert!(matches!(
                pending.recv_timeout(Duration::from_millis(350)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            lock.commit().unwrap();
            pending.recv().unwrap().unwrap();
        });
        assert_eq!(history.load().unwrap(), [("pending".into(), false)]);
    }

    #[test]
    fn independent_writers_keep_a_bounded_suffix() {
        let home = tempfile::tempdir().unwrap();
        let mut a = Workspace::new(home.path().join("inputs"), "/a".into());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for id in 0..2 {
                let mut a = Workspace::new(a.dir.clone(), a.cwd.clone());
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for i in 0..10 {
                        a.apply(add(format!("{id} {i}"), false)).unwrap();
                    }
                });
            }
        });
        assert_eq!(a.load().unwrap().len(), 20);
        let large = "界".repeat(ion_tui::input::PASTE_LIMIT / 3);
        a.apply(add(large.clone(), false)).unwrap();
        let after_large = a.load().unwrap();
        assert_eq!(after_large.len(), 21);
        assert_eq!(after_large[0], (large, false));
        let medium_a = "a".repeat(600 * 1024);
        let medium_b = "b".repeat(600 * 1024);
        a.apply(add(medium_a.clone(), false)).unwrap();
        a.apply(add(medium_b.clone(), false)).unwrap();
        let after_pair = a.load().unwrap();
        assert_eq!(after_pair.len(), 23);
        assert_eq!(after_pair[0].0, medium_b);
        assert_eq!(after_pair[1].0, medium_a);
        for i in 0..=Composer::HISTORY_LIMIT {
            a.apply(add(format!("input {i}"), false)).unwrap();
        }
        let entries = a.load().unwrap();
        assert_eq!(entries.len(), Composer::HISTORY_LIMIT);
        assert_eq!(entries.last().unwrap().0, "input 1");
        assert_eq!(
            a.connection()
                .unwrap()
                .0
                .query_row("SELECT count(*) FROM inputs", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            Composer::HISTORY_LIMIT as i64
        );
    }
}
