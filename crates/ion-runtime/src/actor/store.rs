use std::{
    collections::HashMap,
    io::{Read, Seek},
    path::{Path, PathBuf},
    thread,
};

use ion_core::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, MemJournal, Record, Seq,
    SessionId, SqliteJournal, TurnId,
};
use ion_wire::{ContentPart, Usage};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

use crate::{Notice, RuntimeError, ToolCapture, TurnSummary};

enum JournalStore {
    Sqlite(SqliteJournal),
    Mem(MemJournal),
}

impl JournalStore {
    pub(super) fn memory() -> Self {
        Self::Mem(MemJournal::new(id()))
    }

    pub(super) fn open(path: &Path, create: bool) -> Result<(Self, PathBuf), RuntimeError> {
        let db = if create && !path.try_exists()? {
            match SqliteJournal::open_new(path, id()) {
                Ok(db) => db,
                Err(err) if path.try_exists()? => {
                    SqliteJournal::open_existing(path).map_err(|_| err)?
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            SqliteJournal::open_existing(path)?
        };
        Ok((Self::Sqlite(db), path.canonicalize()?))
    }

    pub(super) fn journal(&self) -> &dyn Journal {
        match self {
            Self::Sqlite(db) => db,
            Self::Mem(db) => db,
        }
    }

    pub(super) fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, RuntimeError> {
        let db: &mut dyn Journal = match self {
            Self::Sqlite(db) => db,
            Self::Mem(db) => db,
        };
        Ok(db.commit(plan)?)
    }
}

pub(super) type Lease = mpsc::Sender<Job>;
type Job = Box<dyn FnOnce(&mut Owner) + Send>;

pub(super) struct Store {
    tx: mpsc::Sender<Job>,
    thread: thread::JoinHandle<()>,
    capture_limit: usize,
}

const MEMORY_CAPTURE: usize = 2 * 1024 * 1024;
const DISK_CAPTURE: usize = 32 * 1024 * 1024;

pub(super) struct Owner {
    db: JournalStore,
    index: Index,
    notices: broadcast::Sender<Notice>,
}

impl Store {
    pub(super) async fn open(
        path: Option<(PathBuf, bool)>,
        notices: broadcast::Sender<Notice>,
    ) -> Result<(Self, Option<PathBuf>), RuntimeError> {
        let capture_limit = if path.is_some() {
            DISK_CAPTURE
        } else {
            MEMORY_CAPTURE
        };
        let (tx, mut rx) = mpsc::channel::<Job>(1);
        let (ready, open) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("ion-store".into())
            .spawn(move || match Owner::open(path, notices) {
                Ok((mut owner, path)) => {
                    if ready.send(Ok(path)).is_ok() {
                        while let Some(job) = rx.blocking_recv() {
                            job(&mut owner);
                        }
                    }
                }
                Err(err) => {
                    let _ = ready.send(Err(err));
                }
            })?;
        let path = open.await.map_err(|_| RuntimeError::Closed)??;
        Ok((
            Self {
                tx,
                thread,
                capture_limit,
            },
            path,
        ))
    }

    pub(super) fn port(&self) -> Port {
        Port {
            tx: self.tx.downgrade(),
            capture_limit: self.capture_limit,
        }
    }

    pub(super) async fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        self.port().call(job).await
    }

    pub(super) async fn close(self) -> Result<(), RuntimeError> {
        drop(self.tx);
        tokio::task::spawn_blocking(move || self.thread.join())
            .await
            .map_err(super::join_error)?
            .map_err(|_| std::io::Error::other("store owner panicked"))?;
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Port {
    tx: mpsc::WeakSender<Job>,
    pub(super) capture_limit: usize,
}

impl Port {
    pub(super) fn retain(&self) -> Option<Lease> {
        self.tx.upgrade()
    }

    pub(super) async fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.retain()
            .ok_or(RuntimeError::Closed)?
            .send(Box::new(move |owner| {
                let _ = tx.send(job(owner));
            }))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)?
    }
}

impl Owner {
    fn open(
        path: Option<(PathBuf, bool)>,
        notices: broadcast::Sender<Notice>,
    ) -> Result<(Self, Option<PathBuf>), RuntimeError> {
        let (db, path) = match path {
            Some((path, create)) => {
                let (db, path) = JournalStore::open(&path, create)?;
                (db, Some(path))
            }
            None => (JournalStore::memory(), None),
        };
        let index = Index::load(&db)?;
        Ok((Self { db, index, notices }, path))
    }

    pub(super) fn journal(&self) -> &dyn Journal {
        self.db.journal()
    }

    pub(super) fn apply_plan(
        &mut self,
        plan: Option<CommitPlan>,
    ) -> Result<(Option<CommitOutcome>, Vec<Record>), RuntimeError> {
        match plan {
            Some(plan) => self.commit(plan).map(|(out, records)| (Some(out), records)),
            None => Ok((None, Vec::new())),
        }
    }

    pub(super) fn commit(
        &mut self,
        plan: CommitPlan,
    ) -> Result<(CommitOutcome, Vec<Record>), RuntimeError> {
        let start = plan.expected_rev.0;
        let entries = plan.entries.clone();
        let out = self.db.commit(plan)?;
        let mut records = Vec::new();
        if matches!(out, CommitOutcome::Applied(_)) {
            for (i, entry) in entries.into_iter().enumerate() {
                let rec = Record {
                    seq: Seq(start + i as u64 + 1),
                    entry,
                };
                self.index.apply(&rec);
                let _ = self.notices.send(Notice::Committed(rec.clone()));
                records.push(rec);
            }
        }
        Ok((out, records))
    }

    pub(super) fn status(&self) -> (Seq, Option<TurnId>) {
        (self.index.rev, self.index.active)
    }

    pub(super) fn summary(&self, turn: TurnId) -> Option<TurnSummary> {
        self.index.ended.get(&turn).cloned()
    }

    pub(super) fn project(&self, p: &crate::RuntimeProfile) -> ion_core::ProjectedContext {
        ion_core::project_with_envelope(
            &self.index.context,
            &p.model.provider,
            &p.context,
            p.envelope(),
        )
    }

    pub(super) fn seal(
        &mut self,
        raw: Option<Vec<u8>>,
        capture: Option<ToolCapture>,
        complete: bool,
    ) -> Result<Option<ArtifactRef>, RuntimeError> {
        let id = ArtifactId(Uuid::now_v7().to_string());
        let (raw, complete) = if let Some(mut capture) = capture {
            capture.file.rewind()?;
            let complete = complete && capture.complete;
            let mut reader = capture.file.take(capture.bytes as u64);
            match &mut self.db {
                JournalStore::Sqlite(db) => {
                    return Ok(Some(db.seal_artifact(
                        id,
                        reader,
                        complete,
                        Some(capture.bytes as u64),
                    )?));
                }
                JournalStore::Mem(_) => {
                    let mut bytes = Vec::new();
                    reader
                        .by_ref()
                        .take(MEMORY_CAPTURE as u64)
                        .read_to_end(&mut bytes)?;
                    let complete = complete && bytes.len() == capture.bytes;
                    (bytes, complete)
                }
            }
        } else if let Some(raw) = raw {
            if let JournalStore::Sqlite(db) = &mut self.db {
                return Ok(Some(db.write_artifact(id, &raw, complete)?));
            }
            (raw, complete)
        } else {
            return Ok(None);
        };
        let span = ArtifactRef {
            id: id.clone(),
            bytes: raw.len() as u64,
            sha256: Sha256::digest(&raw).into(),
            complete,
        };
        self.index.artifacts.insert(id, raw);
        Ok(Some(span))
    }
}

fn id() -> SessionId {
    SessionId(Uuid::now_v7().to_string())
}

#[derive(Default)]
struct Index {
    rev: Seq,
    active: Option<TurnId>,
    context: Vec<Record>,
    compacted_at: Option<Seq>,
    ended: HashMap<TurnId, TurnSummary>,
    artifacts: HashMap<ArtifactId, Vec<u8>>,
    text: String,
    usage: Usage,
}

impl Index {
    fn load(store: &JournalStore) -> Result<Self, RuntimeError> {
        let mut out = Self::default();
        loop {
            let page = store.journal().records_from(out.rev, 256)?;
            if page.is_empty() {
                return Ok(out);
            }
            for rec in page {
                out.apply(&rec);
            }
        }
    }

    fn apply(&mut self, rec: &Record) {
        self.rev = rec.seq;
        match &rec.entry {
            Entry::TurnStarted { turn, .. } => self.active = Some(*turn),
            Entry::AssistantCommitted { msg, usage, .. } => {
                for part in &msg.parts {
                    if let ContentPart::Text(text) = part {
                        self.text.push_str(text);
                    }
                }
                if let Some(u) = usage {
                    let total = &mut self.usage;
                    total.input = total.input.saturating_add(u.input);
                    total.output = total.output.saturating_add(u.output);
                    total.cache_read = total.cache_read.saturating_add(u.cache_read);
                    total.cache_write = total.cache_write.saturating_add(u.cache_write);
                }
            }
            Entry::TurnEnded { turn, outcome, .. } => {
                self.active = None;
                self.ended.insert(
                    *turn,
                    TurnSummary {
                        turn: *turn,
                        outcome: outcome.clone(),
                        text: std::mem::take(&mut self.text),
                        usage: std::mem::take(&mut self.usage),
                    },
                );
            }
            Entry::Compaction {
                covered_through, ..
            } => {
                // A compaction can leave recent turns that precede its own record.
                let n = self
                    .context
                    .partition_point(|rec| rec.seq <= *covered_through);
                self.context.drain(..n);
                if let Some(seq) = self.compacted_at.replace(rec.seq)
                    && seq > *covered_through
                {
                    let i = self.context.partition_point(|rec| rec.seq < seq);
                    self.context.remove(i);
                }
            }
            _ => {}
        }
        if matches!(
            rec.entry,
            Entry::TurnStarted { .. }
                | Entry::SteerAdmitted { .. }
                | Entry::AssistantCommitted { .. }
                | Entry::ToolResult { .. }
                | Entry::Compaction { .. }
                | Entry::TurnEnded { .. }
        ) {
            self.context.push(rec.clone());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn owner_leaves_tokio_and_holds_the_writer_until_effect_custody_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (store, _) = Store::open(Some((path.clone(), true)), broadcast::channel(1).0)
            .await
            .unwrap();
        store
            .call(|_| {
                assert!(tokio::runtime::Handle::try_current().is_err());
                Ok(())
            })
            .await
            .unwrap();

        let lease = store.port().retain().unwrap();
        let closed = tokio::spawn(store.close());
        assert!(SqliteJournal::open_existing(&path).is_err());
        drop(lease);
        closed.await.unwrap().unwrap();
        assert!(SqliteJournal::open_existing(&path).is_ok());
    }
}
