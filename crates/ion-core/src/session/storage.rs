//! Session-owned custody of blocking storage work. This is neither another
//! writer nor a durable work queue: all lanes use the existing Session Store.
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::operation::{Executor, OperationError, OperationFailure, OperationOwner};

use super::reconciliation::PageStart;
use super::{
    JournalBookmark, JournalCut, JournalPage, RequestKey, RequestReceipt, Session, SessionError,
    SessionStatus, SessionView,
};

/// A serial lane for blocking Session operations on Tokio's blocking pool.
///
/// Each lane retains one actual operation at a time. Overlapping calls, including
/// reuse while an abandoned call is still running, fail with `OperationActive`;
/// create a separate lane for independent concurrent tasks. Dropping a wait does
/// not cancel its storage work. Unread failures prevent reuse and are reported by
/// Session shutdown, which joins the actual blocking tasks before returning.
///
/// The lane keeps the Session writer lease alive. Session shutdown closes both
/// existing lanes and the creation of new lanes. Use `SessionReader` for explicit
/// read-only access after shutdown.
pub struct SessionIo {
    session: Arc<Session>,
    owner: Arc<OperationOwner>,
    access: Access,
}

impl SessionIo {
    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub(super) fn new(session: &Arc<Session>) -> Result<Self, SessionError> {
        Ok(Self {
            session: session.clone(),
            owner: session.storage.register()?,
            access: Access::ReadWrite,
        })
    }

    pub(super) fn new_transferred(session: &Arc<Session>) -> Result<Self, SessionError> {
        Ok(Self {
            session: session.clone(),
            owner: session.storage.register_access(Access::Transferred)?,
            access: Access::Transferred,
        })
    }

    /// Run the entire blocking operation, including lock acquisition, validation,
    /// reads, commits and publication, off the async executor. Admission occurs
    /// when this future is polled, not when it is constructed.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Session) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, SessionError> {
        self.run_with(work).await
    }

    pub(crate) async fn run_with<T, E>(
        &self,
        work: impl FnOnce(&Session) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: Send + OperationFailure + From<OperationError> + 'static,
    {
        let session = self.session.clone();
        self.session
            .storage
            .run(&self.owner, self.access, move || work(&session))
            .await
    }

    // Initial ownership transfer is new admission, unlike later settlement by
    // an already-transferred job. Even a reserved capability must require Open.
    pub(crate) async fn run_open<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Session) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let session = self.session.clone();
        self.session
            .storage
            .run(&self.owner, Access::ReadWrite, move || work(&session))
            .await
    }

    // Code Mode guests may occupy the entire Tokio blocking pool while waiting
    // for inspection. Keep this bounded, independently provisioned leaf in the
    // same lane registry, including Store selection and thread cleanup.
    pub(crate) async fn run_on_thread<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Session) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let admission = self.session.storage.admit(self.access)?;
        let session = self.session.clone();
        let operation = self
            .owner
            .start(tokio_util::sync::CancellationToken::new(), async move {
                let (sender, result) = tokio::sync::oneshot::channel();
                let worker = std::thread::Builder::new()
                    .name("ion-code-inspection".into())
                    .spawn(move || {
                        let outcome = work(&session);
                        drop(session);
                        let _ = sender.send(outcome);
                    })?;
                let mut worker = JoinedThread(Some(worker));
                let outcome = result.await;
                if let Err(panic) = worker.0.take().expect("retained inspection thread").join() {
                    std::panic::resume_unwind(panic);
                }
                outcome.map_err(|error| {
                    SessionError::Storage(format!("inspection worker failed: {error}"))
                })?
            });
        drop(admission);
        operation.await
    }
}

// Normally only thread exit remains after its completion signal. If the owning
// Tokio task is aborted or panics first, its destruction must still join actual
// I/O before Operation custody can report that task finished. Runtime teardown
// may therefore block here; dropping a JoinHandle must never detach the reader.
struct JoinedThread(Option<std::thread::JoinHandle<()>>);

impl Drop for JoinedThread {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

/// A serial, read-only lane on the Session's existing Store and blocking pool.
///
/// Reads remain available after completed shutdown, including failed shutdown.
/// They are rejected while shutdown is joining work. Dropping a read wait does
/// not release its work or writer lease; the next shutdown joins it. Overlapping
/// calls and unread failures have the same custody rules as `SessionIo`.
pub struct SessionReader {
    session: Arc<Session>,
    owner: Arc<OperationOwner>,
}

impl SessionReader {
    pub(super) fn new(session: &Arc<Session>) -> Result<Self, SessionError> {
        Ok(Self {
            session: session.clone(),
            owner: session.storage.register_access(Access::ReadOnly)?,
        })
    }

    /// Capture an acknowledged journal cut, then read its first append-order
    /// page. Start after `since`, or at the beginning if no bookmark is given.
    /// A bookmark is valid only for the same Session and journal incarnation.
    pub async fn read_entries(
        &self,
        since: Option<JournalBookmark>,
    ) -> Result<JournalPage, SessionError> {
        self.run(move |session| session.read_journal_page(PageStart::New(since)))
            .await
    }

    /// Read after `after` up to the original cut, even if more entries have
    /// since committed. The caller may resume after the last entry it actually
    /// consumed, without consuming the entire previous page. Zero starts at
    /// the beginning; any nonzero anchor must exist in the cut.
    pub async fn continue_entries(
        &self,
        cut: JournalCut,
        after: u64,
    ) -> Result<JournalPage, SessionError> {
        self.run(move |session| session.read_journal_page(PageStart::Continue(cut, after)))
            .await
    }

    pub async fn view(&self) -> Result<SessionView, SessionError> {
        self.map_view(std::convert::identity).await
    }

    /// Materialize and project owned records in one retained blocking leaf.
    /// The projection receives no Session/write authority and runs after Store
    /// locks are released. Use this for expensive exports and serialization;
    /// abandoning the wait retains both materialization and projection.
    pub async fn map_view<T: Send + 'static>(
        &self,
        project: impl FnOnce(SessionView) -> T + Send + 'static,
    ) -> Result<T, SessionError> {
        self.run(move |session| Ok(project(session.view()?))).await
    }

    /// Read the latest committed assistant text on the selected path.
    pub async fn last_assistant_text(&self) -> Result<Option<String>, SessionError> {
        self.run(Session::last_assistant_text).await
    }

    /// Project one navigation point at a time and finish the result on the
    /// retained blocking lane, for example by encoding a reply.
    pub async fn map_context_points<P, T: Send + 'static>(
        &self,
        entry: Option<u64>,
        mut project: impl FnMut(super::ContextPosition, super::ContextPoint) -> P + Send + 'static,
        finish: impl FnOnce(super::ContextPosition, Vec<P>) -> T + Send + 'static,
    ) -> Result<T, SessionError> {
        self.run(move |session| {
            let mut output = Vec::new();
            let position = session.visit_context_points(entry, |position, point| {
                output.push(project(position, point));
            })?;
            Ok(finish(position, output))
        })
        .await
    }

    /// Project Turn inputs and closures one at a time on the retained lane.
    pub async fn map_turns<P, T: Send + 'static>(
        &self,
        turn: Option<u64>,
        ended_only: bool,
        mut project: impl FnMut(super::TurnSummary) -> P + Send + 'static,
        finish: impl FnOnce(Vec<P>) -> T + Send + 'static,
    ) -> Result<T, SessionError> {
        self.run(move |session| {
            let mut output = Vec::new();
            session.visit_turns(turn, ended_only, |turn| output.push(project(turn)))?;
            Ok(finish(output))
        })
        .await
    }

    /// Project terminal history in a retained read, without a full SessionView.
    pub async fn map_presentation<T: Send + 'static>(
        &self,
        after: Option<super::PresentationCursor>,
        project: impl FnOnce(super::SessionPresentation) -> T + Send + 'static,
    ) -> Result<T, SessionError> {
        self.run(move |session| Ok(project(session.presentation(after)?)))
            .await
    }

    pub async fn transcript_page(
        &self,
        cursor: Option<super::TranscriptCursor>,
    ) -> Result<Option<super::TranscriptPage>, SessionError> {
        self.run(move |session| session.transcript_page(cursor))
            .await
    }

    /// Fold a committed top-level tool walk in a retained worker. The visitor
    /// receives one borrowed activity at a time, newest first.
    pub async fn fold_committed_tools<T: Send + 'static>(
        &self,
        mut output: T,
        mut visit: impl FnMut(&mut T, std::num::NonZeroUsize, &crate::TranscriptActivity)
        + Send
        + 'static,
    ) -> Result<T, SessionError> {
        self.run(move |session| {
            session
                .visit_committed_tools(|number, activity| visit(&mut output, number, activity))?;
            Ok(output)
        })
        .await
    }

    pub async fn tool_evidence(
        &self,
        cursor: Option<super::ToolEvidenceCursor>,
        target: super::ToolEvidenceTarget,
    ) -> Result<Option<super::ToolEvidence>, SessionError> {
        self.run(move |session| session.tool_evidence(cursor, target))
            .await
    }

    /// Read up to 16 KiB from one retained capture in a committed, top-level
    /// command observation. The capture index is zero-based within that result.
    /// Appends never add observations to the cursor's cut. Select a fresh tool
    /// after changing the Session or its selected context.
    pub async fn tool_capture_page(
        &self,
        cursor: super::ToolEvidenceCursor,
        occurrence: crate::ToolOccurrence,
        index: usize,
        offset: u64,
    ) -> Result<super::ToolCapturePage, SessionError> {
        self.run(move |session| session.tool_capture_page(cursor, occurrence, index, offset))
            .await
    }

    pub async fn transcript_evidence(
        &self,
        page: super::TranscriptCursor,
        source: crate::TranscriptSource,
    ) -> Result<Option<crate::TranscriptProjection>, SessionError> {
        self.run(move |session| session.transcript_evidence(page, source))
            .await
    }

    pub async fn status(&self) -> Result<SessionStatus, SessionError> {
        self.run(Session::status).await
    }

    pub async fn context_position(&self) -> Result<super::ContextPosition, SessionError> {
        self.run(Session::context_position).await
    }

    /// The active committed Turn, without loading its transcript.
    pub async fn unfinished_turn(&self) -> Result<Option<u64>, SessionError> {
        self.run(|session| Ok(session.lock_store()?.working.state.active))
            .await
    }

    /// Find the recovery cut only when the delivery key owns the active Turn.
    /// This is a passive read, not authority to resume it.
    pub async fn recovery_for_request(
        &self,
        key: &RequestKey,
    ) -> Result<Option<super::RecoveryState>, SessionError> {
        let key = key.clone();
        self.run(move |session| session.recovery_for_request(&key))
            .await
    }

    /// Read committed acceptance and closure from the live journal, including
    /// for a pathless Session. Unlike `SessionHistory`, this retains the Session.
    pub async fn request_receipt(
        &self,
        key: &RequestKey,
    ) -> Result<Option<RequestReceipt>, SessionError> {
        let key = key.clone();
        self.run(move |session| session.request_receipt(&key)).await
    }

    pub async fn reconcile_request(
        &self,
        key: &RequestKey,
        input: &ion_ai::Message,
    ) -> Result<Option<RequestReceipt>, SessionError> {
        let key = key.clone();
        let input = input.clone();
        self.run(move |session| session.reconcile_request(&key, &input))
            .await
    }

    // Deliberately private: public callers cannot smuggle a write through this
    // lane after write-capable admission has closed.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Session) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let session = self.session.clone();
        self.session
            .storage
            .run(&self.owner, Access::ReadOnly, move || work(&session))
            .await
    }
}

impl Session {
    // Evidence queries carry immutable row coordinates or an explicit upper
    // bound selected at preparation. Appends between preparation and this read
    // must not expand that selection. Only internal SQL/projection runs here.
    pub(super) fn read_evidence<T, E: From<SessionError>>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        if !self.is_persisted() {
            let store = self.lock_store()?;
            return read(&store.connection);
        }
        let connection = self.open_file_reader()?;
        let snapshot = connection
            .unchecked_transaction()
            .map_err(SessionError::from)?;
        if super::read_header(&snapshot)?.provider_session_id != self.provider_session_id() {
            return Err(SessionError::InvalidDatabase.into());
        }
        read(&snapshot)
    }
}

#[derive(Default)]
pub(super) struct StorageWork {
    executor: Executor,
    pub(super) retirement: super::retirement::RetirementWork,
    pub(super) children: super::SessionRetirements,
    state: Mutex<State>,
    shutdown: tokio::sync::Mutex<()>,
    admissions_changed: tokio::sync::Notify,
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    ReadWrite,
    ReadOnly,
    // Reserved only by live background admission while Open. The destination's
    // existing job custody owns later use, not the parent's engine lifetime.
    Transferred,
}

#[derive(Default)]
enum Phase {
    #[default]
    Open,
    Closing,
    Closed,
}

impl Phase {
    fn admits(&self, access: Access) -> bool {
        matches!(self, Self::Open)
            || matches!(access, Access::Transferred)
            || matches!((self, access), (Self::Closed, Access::ReadOnly))
    }
}

#[derive(Default)]
struct State {
    phase: Phase,
    admissions: usize,
    owners: Vec<Arc<OperationOwner>>,
}

// Reserve admission under the registry lock, then start work outside it. Owner
// startup can notify waiters or drop caller-owned captures on refusal. Shutdown
// waits for these short reservations before taking its stable owner snapshot.
struct Admission<'a>(&'a StorageWork);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        {
            let mut state = self
                .0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.admissions -= 1;
        }
        self.0.admissions_changed.notify_one();
    }
}

impl StorageWork {
    #[cfg(any(unix, test))]
    pub(super) fn new(executor: Executor) -> Self {
        Self {
            executor,
            ..Self::default()
        }
    }

    pub(super) fn take_owners(&self) -> Vec<Arc<OperationOwner>> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owners,
        )
    }

    pub(super) fn owners(&self) -> Vec<Arc<OperationOwner>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owners
            .clone()
    }

    pub(super) async fn run<T, E>(
        &self,
        owner: &Arc<OperationOwner>,
        access: Access,
        work: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: Send + OperationFailure + From<OperationError> + 'static,
    {
        let admission = self.admit(access)?;
        let operation = owner.start_blocking(tokio_util::sync::CancellationToken::new(), work);
        drop(admission);
        operation.await
    }

    pub(super) fn reserve_sync<'a>(
        &self,
        owner: &'a OperationOwner,
    ) -> Result<crate::IdleSession<'a>, OperationError> {
        let _admission = self.admit(Access::ReadWrite)?;
        owner.try_lock()
    }

    fn admit(&self, access: Access) -> Result<Admission<'_>, OperationError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.phase.admits(access) {
            return Err(OperationError::Closed);
        }
        state.admissions += 1;
        Ok(Admission(self))
    }

    pub(super) fn register(&self) -> Result<Arc<OperationOwner>, OperationError> {
        self.register_access(Access::ReadWrite)
    }

    fn register_access(&self, access: Access) -> Result<Arc<OperationOwner>, OperationError> {
        self.prune();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only already-reserved transferred lanes survive closing. This is not
        // a factory for new write authority after Session shutdown.
        if !state.phase.admits(access)
            || (matches!(access, Access::Transferred) && !matches!(state.phase, Phase::Open))
        {
            return Err(OperationError::Closed);
        }
        let owner = Arc::new(OperationOwner::new(self.executor.clone()));
        state.owners.push(owner.clone());
        Ok(owner)
    }

    fn prune(&self) {
        let owners = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owners
            .clone();
        // Owner polling, notifications and destruction of retained caller
        // outcomes must happen outside the registry lock. Only remove owners
        // held solely by the registry and this snapshot, with no unread failure.
        let idle: Vec<_> = owners
            .iter()
            .filter(|owner| Arc::strong_count(owner) == 2 && owner.try_lock().is_ok())
            .collect();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.owners.retain(|owner| {
                Arc::strong_count(owner) != 2
                    || !idle.iter().any(|candidate| Arc::ptr_eq(owner, candidate))
            });
        }
        // `owners` still retains every removed owner until after unlocking.
    }

    pub(super) async fn shutdown(&self) -> Result<(), String> {
        let _shutdown = self.shutdown.lock().await;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase = Phase::Closing;
        let owners = loop {
            let changed = self.admissions_changed.notified();
            let owners = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.admissions == 0).then(|| state.owners.clone())
            };
            if let Some(owners) = owners {
                break owners;
            }
            changed.await;
        };
        // Ordinary write admission stays closed; readers and privately reserved
        // transferred lanes retain their explicit access. This cut joins leaf
        // I/O, not transferred native jobs: their existing destination custody
        // can admit later settlement, including during this join. Join every
        // owner after failure. Cancellation retains Closing and task custody.
        let mut errors = Vec::new();
        for owner in owners {
            if let Err(error) = owner.join().await {
                errors.push(error.to_string());
            }
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase = Phase::Closed;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
mod reader_tests;
#[cfg(test)]
mod tests;
