use std::{
    borrow::Cow,
    io::{Read, Seek},
    path::PathBuf,
    sync::Arc,
    thread,
};

use crate::turn::lifecycle::Output;
use crate::turn::{Envelope, Timeline};
use ion_session::sqlite::HistoryBinding;
use ion_session::{
    ArtifactId, ArtifactRef, CommitOutcome, CommitPlan, Entry, Journal, LiveTail, MemJournal,
    Record, Seq, SessionId, SqliteJournal, TurnId,
};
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
    fenced: bool,
    capture_limit: usize,
}

const MEMORY_CAPTURE: usize = MemJournal::ARTIFACT_LIMIT;
const DISK_CAPTURE: usize = 32 * 1024 * 1024;

pub(super) struct Owner {
    #[cfg(test)]
    lose_end_ack: bool,
    db: JournalStore,
    index: Index,
    notices: broadcast::Sender<Notice>,
    rev: Seq,
    turn: Option<TurnId>,
    live: Arc<LiveTail>,
}

pub(super) struct Opened {
    pub id: SessionId,
    pub history: Option<HistoryBinding>,
    pub output: Output,
}

impl Store {
    pub(super) async fn open(
        path: Option<Disk>,
        notices: broadcast::Sender<Notice>,
        workspace: Option<String>,
    ) -> Result<(Self, Opened), RuntimeError> {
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
                    Ok((mut owner, opened)) => {
                        if ready.send(Ok(opened)).is_ok() {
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
        let opened = open.await.map_err(|_| RuntimeError::Closed)??;
        Ok((
            Self {
                tx,
                thread,
                fenced: false,
                capture_limit,
            },
            opened,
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
        self.check_writer()?;
        self.port().call(job).await
    }

    fn check_writer(&self) -> Result<(), RuntimeError> {
        if self.fenced {
            return Err(ion_session::JournalError::Fenced.into());
        }
        Ok(())
    }

    /// Queue rejection is clean. Once queued, dropping the actor's await must
    /// not allow another decision against a potentially advanced journal.
    pub(super) async fn commit<T: Send + 'static>(
        &mut self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        self.check_writer()?;
        let ack = self.port().enqueue(job).await?;
        self.fenced = true;
        let result = ack.await.map_err(|_| {
            ion_session::JournalError::CommitUncertain("store lost commit acknowledgement".into())
        })?;
        self.fenced = super::check_commit(&result).is_err();
        result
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

    /// Reserve before copying a snapshot; a full queue can skip this update.
    pub(super) fn try_live(&self, turn: TurnId, tail: &LiveTail) -> Result<(), RuntimeError> {
        let tx = self.retain().ok_or(RuntimeError::Closed)?;
        let permit = match tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(RuntimeError::Closed),
        };
        let mut tail = tail.clone();
        permit.send(Box::new(move |s| {
            if s.turn == Some(turn) {
                // Dispatch fixes the slot order. Only removals can occur between
                // snapshots; a sibling's progress must not revive a finished call.
                let mut active = s.live.active_tools.iter().peekable();
                tail.active_tools.retain(|tool| {
                    tool.occ.is_none() || active.next_if(|a| a.occ == tool.occ).is_some()
                });
                s.set_live(tail);
            }
        }));
        Ok(())
    }

    pub(super) fn retain(&self) -> Option<Lease> {
        self.tx.upgrade()
    }

    pub(super) async fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        self.enqueue(job)
            .await?
            .await
            .map_err(|_| RuntimeError::Closed)?
    }

    async fn enqueue<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Owner) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T, RuntimeError>>, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.retain()
            .ok_or(RuntimeError::Closed)?
            .send(Box::new(move |owner| {
                let _ = tx.send(job(owner));
            }))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        Ok(rx)
    }
}

impl Owner {
    fn open(
        path: Option<Disk>,
        notices: broadcast::Sender<Notice>,
        workspace: Option<&str>,
    ) -> Result<(Self, Opened), RuntimeError> {
        let mut index = Index::default();
        let (db, binding) = match path {
            Some(disk) => {
                let visit = |rec| index.apply(Cow::Owned(rec));
                let db = match disk {
                    Disk::New(path) => SqliteJournal::open_new_in(path, id(), workspace)?,
                    Disk::Existing(path) => SqliteJournal::open_existing_visit(path, visit)?,
                    Disk::Either(path) => {
                        SqliteJournal::open_or_create_visit(path, id(), workspace, visit)?
                    }
                };
                let binding = db
                    .history_binding()
                    .ok_or(ion_session::JournalError::Fenced)?;
                (JournalStore::Sqlite(db), Some(binding))
            }
            None => (JournalStore::memory(), None),
        };
        let head = db.journal().head()?;
        let output = Output::recover(&index.context);
        Ok((
            Self {
                #[cfg(test)]
                lose_end_ack: false,
                db,
                index,
                notices,
                rev: head.rev,
                turn: head.active.as_ref().map(|a| a.turn),
                live: Arc::default(),
            },
            Opened {
                id: head.session,
                history: binding,
                output,
            },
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

    pub(super) fn reopen_state(&self) -> Result<ion_session::sqlite::ReopenState, RuntimeError> {
        match &self.db {
            JournalStore::Sqlite(db) => Ok(db.reopen_state()?),
            JournalStore::Mem(_) => Err(RuntimeError::InvalidConfig(
                "reopen state requires a file-backed session".into(),
            )),
        }
    }

    pub(super) fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, RuntimeError> {
        let mut out = self.db.commit(plan)?;
        if let CommitOutcome::Applied(records) = &mut out {
            // SQLite committed, but neither the projection nor observers have seen it.
            #[cfg(test)]
            if self.lose_end_ack
                && records
                    .iter()
                    .any(|r| matches!(r.entry, Entry::TurnEnded { .. }))
            {
                return Err(ion_session::JournalError::CommitUncertain(
                    "lost end acknowledgement".into(),
                )
                .into());
            }
            for rec in records {
                self.index.apply(Cow::Borrowed(rec));
                self.rev = rec.seq;
                let mut changed = false;
                match &rec.entry {
                    Entry::ToolResult { occ, .. } => {
                        changed = LiveTail::finish_tool(&mut self.live, *occ);
                    }
                    Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => {
                        self.turn = Some(*turn)
                    }
                    Entry::TurnEnded { .. } => {
                        self.turn = None;
                        self.live = Arc::default();
                    }
                    Entry::TurnResumed { .. }
                    | Entry::AssistantCommitted { .. }
                    | Entry::ModelAborted { .. } => self.live = Arc::default(),
                    _ => {}
                }
                rec.redact();
                if self.notices.receiver_count() != 0 {
                    let _ = self.notices.send(Notice::Committed(rec.clone()));
                }
                if changed {
                    self.publish_live();
                }
            }
        }
        Ok(out)
    }

    pub(super) fn set_live(&mut self, tail: LiveTail) {
        self.live = Arc::new(tail);
        self.publish_live();
    }

    fn publish_live(&self) {
        if self.notices.receiver_count() != 0 {
            let _ = self.notices.send(self.live_notice());
        }
    }

    fn live_notice(&self) -> Notice {
        Notice::Live {
            rev: self.rev,
            turn: self.turn,
            tail: self.live.clone(),
        }
    }

    pub(super) fn revision(&self) -> Seq {
        self.rev
    }

    pub(super) fn replay_page(
        &self,
        after: Seq,
        through: Seq,
        limit: usize,
    ) -> Result<Vec<Record>, RuntimeError> {
        if after >= through {
            return Ok(Vec::new());
        }
        let count = usize::try_from(through.0 - after.0)
            .unwrap_or(usize::MAX)
            .min(limit);
        let rows = self.journal().public_page(after, count)?;
        if rows.is_empty() {
            return Err(RuntimeError::HistoryGap(after.0 + 1));
        }
        for (row, expected) in rows.iter().zip(after.0 + 1..=through.0) {
            if row.seq.0 != expected {
                return Err(RuntimeError::HistoryGap(expected));
            }
        }
        Ok(rows)
    }

    // Take the final page, tail and fresh subscription in one store job.
    // Revision alone cannot distinguish older previews queued at the same head.
    pub(super) fn feed_page(
        &self,
        after: Seq,
    ) -> Result<(std::collections::VecDeque<Notice>, Option<Observer>), RuntimeError> {
        let rows = self.replay_page(after, self.rev, 32)?;
        let end = rows.last().map_or(after, |row| row.seq);
        let mut page: std::collections::VecDeque<_> =
            rows.into_iter().map(Notice::Committed).collect();
        if end < self.rev {
            return Ok((page, None));
        }
        if end == self.rev && self.turn.is_some() {
            page.push_back(self.live_notice());
        }
        Ok((page, Some(self.observe())))
    }

    pub(super) fn observe(&self) -> Observer {
        Observer(self.notices.subscribe())
    }

    pub(super) fn status(
        &self,
        working: bool,
        compacting: bool,
    ) -> Result<SessionStatus, RuntimeError> {
        Ok(SessionStatus::from_head(
            self.journal().head()?,
            working,
            compacting,
            self.live.clone(),
        ))
    }

    pub(super) fn summary(&self, turn: TurnId) -> Result<Option<TurnSummary>, RuntimeError> {
        let mut output = Output::default();
        let mut summary = None;
        let visit = |rec: &Record| summary = output.push(rec);
        match &self.db {
            JournalStore::Sqlite(db) => db.visit_turn_output(turn, visit)?,
            JournalStore::Mem(db) => db.visit_turn_output(turn, visit)?,
        }
        Ok(summary)
    }

    pub(super) fn envelope(
        &self,
        desired: ion_ai::ModelContext,
        profile: &crate::RuntimeProfile,
    ) -> Result<(ion_session::JournalHead, Envelope), RuntimeError> {
        let head = self.journal().head()?;
        let mut env = self
            .index
            .timeline
            .project(&head, self.context(), desired)
            .ok_or_else(|| RuntimeError::InvalidConfig("inconsistent model context".into()))?;
        if super::compact::context::supports_native(profile, &env.source) {
            env.req.native_summary =
                crate::turn::native_summary(self.context(), &env.source, &env.req);
        }
        Ok((head, env))
    }

    // The projection index omits catalog payloads. Keep their invalidation
    // boundary, including attempts that never produced a measured answer.
    pub(super) fn usage_since(&self, env: &Envelope) -> Seq {
        if env.change.is_some() {
            self.rev
        } else {
            self.index.usage_since
        }
    }

    pub(super) fn context(&self) -> &[Record] {
        &self.index.context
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
        let bytes = db.artifact(id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "memory artifact unavailable (missing or evicted)",
            )
        })?;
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
    timeline: Timeline,
    usage_since: Seq,
}

impl Index {
    fn apply(&mut self, rec: Cow<'_, Record>) {
        self.timeline.apply(&rec);
        match &rec.entry {
            Entry::ModelContext { .. } => self.usage_since = rec.seq,
            Entry::OperatorStarted { call, .. } => self.local_operator = !call.include_in_context,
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
        let ended = matches!(rec.entry, Entry::TurnEnded { .. });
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
            self.context.push(rec.into_owned());
        }
        if ended {
            self.local_operator = false;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod recovery;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropped_commit_ack_fences_until_reopen_and_retry_has_no_effects() {
        use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};
        use ion_session::{
            Authority, Committed, Event, JournalError, RequestKey, TurnMachine, WallMs,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lost.db");
        let (mut store, _) =
            Store::open(Some(Disk::New(path.clone())), broadcast::channel(1).0, None)
                .await
                .unwrap();
        let key = RequestKey("once".into());
        let event = Event::Submit {
            key: Some(key.clone()),
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("start".into())],
            },
            authority: Authority::new(
                ModelRef {
                    provider: ProviderId("offline".into()),
                    model: ModelId("script".into()),
                },
                vec![],
                [0; 32],
            ),
            wall_ms: WallMs(1),
        };
        let head = store.call(|s| Ok(s.journal().head()?)).await.unwrap();
        let step = TurnMachine::step(&head, None, event.clone()).unwrap();
        let turn = step.receipt().unwrap();
        // A rejected job was acknowledged and leaves the writer usable.
        assert!(matches!(
            store
                .commit::<()>(|_| Err(JournalError::Busy("test".into()).into()))
                .await,
            Err(RuntimeError::Journal(JournalError::Busy(_)))
        ));
        let (written, ready) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let rev = tokio::select! {
            result = store.commit(move |s| {
                let out = step.commit_sync(|plan| s.commit(plan))?;
                written.send(s.journal().head()?.rev).unwrap();
                wait.blocking_recv().unwrap();
                Ok(out)
            }) => panic!("unexpected acknowledgement: {result:?}"),
            rev = ready => rev.unwrap(),
        };
        assert!(matches!(
            store.commit(|_| Ok(())).await,
            Err(RuntimeError::Journal(JournalError::Fenced))
        ));
        assert!(matches!(
            SqliteJournal::open_existing(&path),
            Err(JournalError::LeaseHeld)
        ));
        release.send(()).unwrap();
        store.close().await.unwrap();

        let mut db = SqliteJournal::open_existing(&path).unwrap();
        let receipt = db.lookup_key(&key).unwrap().unwrap();
        assert_eq!(receipt.turn, turn);
        let retry = TurnMachine::step(&db.head().unwrap(), Some(&receipt), event).unwrap();
        assert!(matches!(retry.commit(&mut db).unwrap(), Committed::Existing(r) if r == receipt));
        assert_eq!(db.head().unwrap().rev, rev);
    }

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
