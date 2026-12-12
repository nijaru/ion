use std::{
    io::{Read, Seek},
    path::PathBuf,
    thread,
};

use ion_core::sqlite::HistoryBinding;
use ion_core::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, LiveTail, MemJournal,
    Record, Seq, SessionId, SqliteJournal, TurnId,
};
use ion_wire::Usage;
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

use crate::{Notice, Observer, RuntimeError, SessionStatus, ToolCapture, TurnSummary};

pub(crate) enum Disk {
    New(PathBuf),
    Existing(PathBuf),
    Either(PathBuf),
}

enum JournalStore {
    Sqlite(SqliteJournal),
    Mem(MemJournal),
}

impl JournalStore {
    pub(super) fn memory() -> Self {
        Self::Mem(MemJournal::new(id()))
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

const MEMORY_CAPTURE: usize = MemJournal::ARTIFACT_LIMIT;
const DISK_CAPTURE: usize = 32 * 1024 * 1024;

pub(super) struct Owner {
    db: JournalStore,
    index: Index,
    notices: broadcast::Sender<Notice>,
    rev: Seq,
    turn: Option<TurnId>,
    live: LiveTail,
}

impl Store {
    pub(super) async fn open(
        path: Option<Disk>,
        notices: broadcast::Sender<Notice>,
        workspace: Option<String>,
    ) -> Result<(Self, Option<HistoryBinding>), RuntimeError> {
        let capture_limit = if path.is_some() {
            DISK_CAPTURE
        } else {
            MEMORY_CAPTURE
        };
        let (tx, mut rx) = mpsc::channel::<Job>(1);
        let (ready, open) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("ion-store".into())
            .spawn(
                move || match Owner::open(path, notices, workspace.as_deref()) {
                    Ok((mut owner, binding)) => {
                        if ready.send(Ok(binding)).is_ok() {
                            while let Some(job) = rx.blocking_recv() {
                                job(&mut owner);
                            }
                        }
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                },
            )?;
        let binding = open.await.map_err(|_| RuntimeError::Closed)??;
        Ok((
            Self {
                tx,
                thread,
                capture_limit,
            },
            binding,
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
pub(crate) struct Port {
    tx: mpsc::WeakSender<Job>,
    pub(super) capture_limit: usize,
}

impl Port {
    pub(super) async fn live(&self, turn: TurnId, tail: LiveTail) -> Result<(), RuntimeError> {
        self.call(move |s| {
            if s.turn == Some(turn) {
                s.set_live(tail);
            }
            Ok(())
        })
        .await
    }

    /// Fire-and-forget live publish for streaming tails: dropping on a
    /// full channel is fine (the next publish supersedes), and commits
    /// on the store thread are never queued behind ephemera.
    pub(super) fn try_live(&self, turn: TurnId, tail: LiveTail) -> Result<(), RuntimeError> {
        let tx = self.retain().ok_or(RuntimeError::Closed)?;
        let job: Job = Box::new(move |s| {
            if s.turn == Some(turn) {
                s.set_live(tail);
            }
        });
        match tx.try_send(job) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(RuntimeError::Closed),
        }
    }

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
        path: Option<Disk>,
        notices: broadcast::Sender<Notice>,
        workspace: Option<&str>,
    ) -> Result<(Self, Option<HistoryBinding>), RuntimeError> {
        let mut index = Index::default();
        let (db, binding) = match path {
            Some(disk) => {
                let visit = |rec| index.apply(&rec);
                let db = match disk {
                    Disk::New(path) => SqliteJournal::open_new_in(path, id(), workspace)?,
                    Disk::Existing(path) => SqliteJournal::open_existing_visit(path, visit)?,
                    Disk::Either(path) => {
                        SqliteJournal::open_or_create_visit(path, id(), workspace, visit)?
                    }
                };
                let binding = db.history_binding().ok_or(ion_core::JournalError::Fenced)?;
                (JournalStore::Sqlite(db), Some(binding))
            }
            None => (JournalStore::memory(), None),
        };
        let head = db.journal().head()?;
        Ok((
            Self {
                db,
                index,
                notices,
                rev: head.rev,
                turn: head.active.as_ref().map(|a| a.turn),
                live: LiveTail::default(),
            },
            binding,
        ))
    }

    pub(super) fn journal(&self) -> &dyn Journal {
        self.db.journal()
    }

    pub(super) fn name(&self) -> Result<Option<String>, RuntimeError> {
        match &self.db {
            JournalStore::Sqlite(db) => Ok(db.name()?),
            JournalStore::Mem(_) => Ok(None),
        }
    }

    pub(super) fn set_name(&mut self, name: Option<&str>) -> Result<(), RuntimeError> {
        match &mut self.db {
            JournalStore::Sqlite(db) => Ok(db.set_name(name)?),
            JournalStore::Mem(_) => Err(RuntimeError::InvalidConfig(
                "session names require a saved session".into(),
            )),
        }
    }

    pub(super) fn reopen_state(&self) -> Result<ion_core::sqlite::ReopenState, RuntimeError> {
        match &self.db {
            JournalStore::Sqlite(db) => Ok(db.reopen_state()?),
            JournalStore::Mem(_) => Err(RuntimeError::InvalidConfig(
                "reopen state requires a file-backed session".into(),
            )),
        }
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
                self.rev = rec.seq;
                match &rec.entry {
                    Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => {
                        self.turn = Some(*turn)
                    }
                    Entry::TurnEnded { .. } => {
                        self.turn = None;
                        self.live = LiveTail::default();
                    }
                    Entry::TurnResumed { .. }
                    | Entry::AssistantCommitted { .. }
                    | Entry::ModelAborted { .. } => self.live = LiveTail::default(),
                    _ => {}
                }
                let rec = rec.into_public();
                if self.notices.receiver_count() != 0 {
                    let _ = self.notices.send(Notice::Committed(rec.clone()));
                }
                records.push(rec);
            }
        }
        Ok((out, records))
    }

    pub(super) fn set_live(&mut self, tail: LiveTail) {
        self.live = tail;
        if self.notices.receiver_count() != 0 {
            let _ = self.notices.send(Notice::Live {
                rev: self.rev,
                turn: self.turn,
                tail: self.live.clone(),
            });
        }
    }

    pub(super) fn observe(&self) -> Observer {
        Observer(self.notices.subscribe())
    }

    pub(super) fn status(
        &self,
        working: bool,
        compacting: bool,
    ) -> Result<SessionStatus, RuntimeError> {
        let head = self.journal().head()?;
        Ok(SessionStatus {
            rev: self.rev,
            active_turn: self.turn,
            operator: head.active.as_ref().is_some_and(|a| a.is_operator()),
            passive: self.turn.is_some() && !working,
            compacting,
            generation: head.active.as_ref().map(|a| a.generation),
            live: self.live.clone(),
        })
    }

    pub(super) fn summary(&self, turn: TurnId) -> Result<Option<TurnSummary>, RuntimeError> {
        let mut text = String::new();
        let mut total = Usage::default();
        let mut summary = None;
        let visit = |rec: &Record| match &rec.entry {
            Entry::AssistantCommitted { msg, usage, .. } => {
                for part in &msg.parts {
                    if let Some(part) = part.text() {
                        text.push_str(part);
                    }
                }
                if let Some(u) = usage {
                    total.input = total.input.saturating_add(u.input);
                    total.output = total.output.saturating_add(u.output);
                    total.cache_read = total.cache_read.saturating_add(u.cache_read);
                    total.cache_write = total.cache_write.saturating_add(u.cache_write);
                }
            }
            Entry::TurnEnded { outcome, .. } => {
                summary = Some(TurnSummary {
                    turn,
                    rev: rec.seq,
                    outcome: outcome.clone(),
                    text: std::mem::take(&mut text),
                    usage: total,
                });
            }
            _ => {}
        };
        match &self.db {
            JournalStore::Sqlite(db) => db.visit_turn_output(turn, visit)?,
            JournalStore::Mem(db) => db.visit_turn_output(turn, visit)?,
        }
        Ok(summary)
    }

    pub(super) fn tool_history(
        &self,
        ctx: &ion_wire::ModelContext,
        change: Option<&ion_wire::ContextChange>,
    ) -> Vec<ion_wire::ToolPeriod> {
        let periods = &self.index.periods;
        if periods.is_empty() || change.is_some_and(ion_wire::ContextChange::resets_declarations) {
            return Vec::new();
        }
        // Current availability is already represented by the request catalog.
        let periods = match periods.split_last() {
            Some(((_, names), rest)) if *names == ctx.disabled => rest,
            _ => periods.as_slice(),
        };
        ion_core::context::tool_history(&self.index.context, &ctx.source, periods)
    }

    pub(super) fn context(&self) -> &[Record] {
        &self.index.context
    }

    pub(super) fn estimate_request_bytes(
        &self,
        p: &crate::RuntimeProfile,
        envelope: usize,
    ) -> usize {
        ion_core::context::estimate_with_recent(
            &self.index.context,
            &p.replay_source(),
            p.context.keep_recent_turns,
            envelope,
        )
    }

    pub(super) fn memory_artifact(
        &self,
        id: &ArtifactId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, RuntimeError> {
        let JournalStore::Mem(db) = &self.db else {
            return Err(RuntimeError::InvalidConfig(
                "memory artifact requires an in-memory session".into(),
            ));
        };
        let bytes = db
            .artifact(id)
            .ok_or_else(|| RuntimeError::InvalidConfig("artifact missing".into()))?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        Ok(bytes[start..start.saturating_add(len).min(bytes.len())].to_vec())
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
            (raw, complete)
        } else {
            return Ok(None);
        };
        match &mut self.db {
            JournalStore::Mem(db) => Ok(Some(db.write_artifact(id, raw, complete)?)),
            JournalStore::Sqlite(db) => Ok(Some(db.write_artifact(id, &raw, complete)?)),
        }
    }
}

fn id() -> SessionId {
    SessionId(Uuid::now_v7().to_string())
}

#[derive(Default)]
struct Index {
    context: Vec<Record>,
    compacted_at: Option<Seq>,
    local_operator: bool,
    disabled: Option<Vec<String>>,
    periods: Vec<(Seq, Vec<String>)>,
}

impl Index {
    fn apply(&mut self, rec: &Record) {
        match &rec.entry {
            Entry::OperatorStarted { call, .. } => self.local_operator = !call.include_in_context,
            Entry::ModelContext {
                change: Some(change),
                ..
            } => {
                use ion_wire::ContextChange;
                if change.resets_declarations() {
                    self.periods.clear();
                }
                match change.as_ref() {
                    ContextChange::Checkpoint(ctx) => {
                        self.disabled = ctx.inline_tools.then(|| ctx.disabled.clone());
                    }
                    ContextChange::Update { disabled, .. } => {
                        if let Some(names) = &mut self.disabled {
                            names.clone_from(disabled);
                        }
                    }
                }
            }
            // Only a committed answer anchors an availability window in replay.
            Entry::AssistantCommitted { .. } => {
                if let Some(names) = &self.disabled {
                    if let Some((end, last)) = self.periods.last_mut()
                        && last == names
                    {
                        *end = rec.seq;
                    } else {
                        self.periods.push((rec.seq, names.clone()));
                    }
                }
            }
            Entry::Compaction {
                covered_through, ..
            } => {
                self.periods.clear();
                self.disabled = None;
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
        if !self.local_operator
            && matches!(
                rec.entry,
                Entry::TurnStarted { .. }
                    | Entry::OperatorStarted { .. }
                    | Entry::SteerAdmitted { .. }
                    | Entry::TurnResumed { .. }
                    | Entry::AuthorityUpdated { .. }
                    | Entry::AssistantCommitted { .. }
                    | Entry::ToolResult { .. }
                    | Entry::ContextPruned { .. }
                    | Entry::Compaction { .. }
                    | Entry::TurnEnded { .. }
            )
        {
            self.context.push(rec.clone());
        }
        if matches!(rec.entry, Entry::TurnEnded { .. }) {
            self.local_operator = false;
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
        let (store, _) = Store::open(Some(Disk::New(path.clone())), broadcast::channel(1).0, None)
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
