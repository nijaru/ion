use futures_util::FutureExt;
use ion_ai::{ContentPart, Effort, Message, ModelRef, Role};
use ion_session::{ExecutionId, Record, RequestKey, Seq, SessionId, SqliteHistory, TurnId};
use std::{path::Path, sync::Arc};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{
    Admission, CompactOutcome, Compaction, FollowUps, InterruptReport, Run, SessionSettings,
    SessionStatus, TurnSummary,
};
use crate::{
    Notice, Observer, RuntimeError,
    actor::{
        command::{Command, InputTarget, Reply, Settlement, StopReply},
        join_error,
    },
};

/// A live interaction handle. Clients share one admission queue and one
/// interrupt settlement. No client owns the actor task or the writer lease.
pub struct SessionClient {
    pub(crate) steering: Arc<super::Steering>,
    pub(crate) follow_ups: Arc<FollowUps>,
    pub(crate) commands: crate::actor::CommandView,
    pub(crate) roster: crate::actor::Roster,
    pub(crate) port: crate::actor::Port,
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) control: mpsc::Sender<StopReply>,
    pub(crate) interrupt: std::sync::Mutex<Option<Settlement<InterruptReport>>>,
    pub(crate) error: watch::Receiver<Option<RuntimeError>>,
    pub(crate) id: SessionId,
    pub(crate) notices: broadcast::WeakSender<Notice>,
    pub(crate) history: Option<ion_session::sqlite::HistoryBinding>,
}

impl SessionClient {
    /// Live process snapshots, including completed jobs that still need collection.
    /// History and clients of other sessions confer no command authority.
    pub fn commands(&self) -> Vec<crate::ManagedCommand> {
        self.commands.snapshot()
    }

    /// Signal an exact live job without disturbing its current collector.
    /// A true return is a stop request, not confirmation of process exit.
    pub fn request_command_stop(&self, id: uuid::Uuid) -> bool {
        self.commands.request_stop(id)
    }

    /// Resolve only a current, directly supervised run. A session ID, old
    /// launch or messaging peer cannot confer control over another run.
    pub fn delegation(&self, run: uuid::Uuid) -> Option<crate::Delegation> {
        self.roster.get(run)
    }

    /// Includes runs still stopping or awaiting a report commit.
    pub fn delegation_count(&self) -> usize {
        self.roster.len()
    }

    /// Snapshot the live runs owned directly by this session.
    pub fn delegations(&self) -> Vec<crate::Delegation> {
        self.roster.list()
    }

    /// Run a user task, including an agent-requested continuation after compaction.
    /// The returned summary identifies the final physical turn, with that turn's usage.
    pub async fn prompt(&self, text: impl Into<String>) -> Result<TurnSummary, RuntimeError> {
        let input = Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text.into())],
        };
        self.submit(input).await?.wait().await
    }

    /// Accept a new prompt and subscribe to its logical completion atomically.
    pub async fn submit(&self, input: Message) -> Result<Run, RuntimeError> {
        self.admit(InputTarget::Fresh, None, input, None)
            .await?
            .into_run()
    }

    /// Cancel before admission or stop a racing commit before dispatch. After
    /// admission, use the returned run to request a stop and await settlement.
    pub async fn submit_fresh(
        &self,
        input: Message,
        cancel: CancellationToken,
    ) -> Result<Run, RuntimeError> {
        self.submit_guarded(None, input, cancel).await?.into_run()
    }

    /// Bind an explicit image to the reviewed route. Unlike ordinary replay
    /// or tool images, do not retry this turn as a text-only request.
    pub async fn submit_image(
        &self,
        model: ModelRef,
        text: String,
        image: ion_ai::ImageData,
    ) -> Result<Run, RuntimeError> {
        let input = Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text), ContentPart::Image(image)],
        };
        self.ask(|tx| Command::Image { model, input, tx }).await
    }

    pub async fn submit_keyed(
        &self,
        key: RequestKey,
        input: Message,
    ) -> Result<Admission, RuntimeError> {
        self.admit(InputTarget::Fresh, Some(key), input, None).await
    }

    /// Cancellation prevents fresh admission, but never hides an existing receipt.
    pub async fn submit_guarded(
        &self,
        key: Option<RequestKey>,
        input: Message,
        cancel: CancellationToken,
    ) -> Result<Admission, RuntimeError> {
        self.admit(InputTarget::Fresh, key, input, Some(cancel))
            .await
    }

    /// Runs an explicitly selected tool in an idle session without starting a model turn.
    /// The supplied arguments are exact: a hook can deny the call but cannot rewrite the recorded intent.
    pub async fn run_tool(&self, call: ion_session::OperatorCall) -> Result<Run, RuntimeError> {
        self.ask(|tx| Command::Operator { call, tx })
            .await?
            .into_run()
    }

    pub async fn steer(
        &self,
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
    ) -> Result<Admission, RuntimeError> {
        self.admit(InputTarget::Turn(turn), key, input, None).await
    }

    pub(crate) async fn admit(
        &self,
        target: InputTarget,
        key: Option<RequestKey>,
        input: Message,
        guard: Option<CancellationToken>,
    ) -> Result<Admission, RuntimeError> {
        if !input.is_user_input() {
            return Err(ion_session::MachineError::InvalidEvent(
                "expected user text or images".into(),
            )
            .into());
        }
        self.ask(|tx| Command::Input {
            target,
            guard,
            key,
            input,
            tx,
        })
        .await
    }

    /// Wait for a specific journal turn, not any subsequent continuation.
    pub async fn wait(&self, turn: TurnId) -> Result<TurnSummary, RuntimeError> {
        self.wait_for(turn, false).await
    }

    /// Join the task, including automatic continuation, tail compaction, and stop hooks.
    /// The current task also reports cleanup failures. Older tasks replay journal
    /// outcomes only; cleanup diagnostics belong to the owning session's close report.
    pub async fn wait_task(&self, turn: TurnId) -> Result<TurnSummary, RuntimeError> {
        self.wait_for(turn, true).await
    }

    async fn wait_for(&self, turn: TurnId, task: bool) -> Result<TurnSummary, RuntimeError> {
        self.settle(self.ask(|tx| Command::Wait { turn, task, tx }).await?)
            .await
    }

    /// The first poll requests a stop or joins one already in progress.
    /// Dropping a waiter does not withdraw the request or cancel cleanup.
    pub async fn interrupt(&self) -> Result<InterruptReport, RuntimeError> {
        self.cancel_follow_ups();
        let rx = {
            // Join before enqueueing: a blocked send could otherwise stop a
            // later task when its caller is next polled.
            let mut slot = self.interrupt.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = &*slot
                && rx.borrow().is_none()
            {
                rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                // All clients coalesce on this slot. Owner shutdown has its own lane.
                self.control.try_send(tx).map_err(|err| match err {
                    mpsc::error::TrySendError::Closed(_) => self.closed(),
                    mpsc::error::TrySendError::Full(_) => ion_session::MachineError::InvalidEvent(
                        "interrupt control slot already occupied".into(),
                    )
                    .into(),
                })?;
                *slot = Some(rx.clone());
                rx
            }
        };
        self.settle(rx).await
    }

    /// Inspect unfinished work without restoring tools or starting a turn.
    pub async fn recovery(&self) -> Result<Option<ExecutionId>, RuntimeError> {
        Ok(self.status_detail().await?.recovery())
    }

    /// Resume only a passive execution matching the supplied snapshot.
    /// Cancel prevents admission; after admission, use the returned run to stop it.
    pub async fn resume(
        &self,
        target: ExecutionId,
        cancel: CancellationToken,
    ) -> Result<Option<Run>, RuntimeError> {
        if cancel.is_cancelled() {
            return Err(RuntimeError::RecoveryCancelled);
        }
        self.ask(|tx| Command::Resume {
            target,
            cancel: cancel.child_token(),
            tx,
        })
        .await
    }

    pub fn observe(&self) -> Observer {
        Observer(match self.notices.upgrade() {
            Some(tx) => tx.subscribe(),
            None => broadcast::channel(1).1,
        })
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub async fn status(&self) -> Result<(Seq, Option<TurnId>), RuntimeError> {
        let status = self.status_detail().await?;
        Ok((status.rev, status.active_turn()))
    }

    pub async fn status_detail(&self) -> Result<SessionStatus, RuntimeError> {
        self.ask(|tx| Command::Status { tx }).await
    }

    pub async fn observe_with_status(&self) -> Result<(Observer, SessionStatus), RuntimeError> {
        self.ask(|tx| Command::Observe { tx }).await
    }

    pub async fn settings(&self) -> Result<SessionSettings, RuntimeError> {
        self.ask(|tx| Command::Settings { tx }).await
    }

    pub async fn set_auto_compact(&self, enabled: bool) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetAutoCompact { enabled, tx }).await
    }

    pub async fn set_effort(&self, effort: Option<Effort>) -> Result<(), RuntimeError> {
        self.set_effort_for(None, effort).await
    }

    pub(crate) async fn set_effort_for(
        &self,
        run: Option<uuid::Uuid>,
        effort: Option<Effort>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetEffort { run, effort, tx }).await
    }

    /// Waits for manual compaction to finish. Dropping the wait does not cancel the work.
    pub async fn compact(
        &self,
        instructions: Option<String>,
    ) -> Result<CompactOutcome, RuntimeError> {
        self.start_compact(instructions).await?.wait().await
    }

    pub async fn start_compact(
        &self,
        instructions: Option<String>,
    ) -> Result<Compaction, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        self.tx
            .send(Command::Compact {
                instructions,
                cancel: cancel.clone(),
                tx,
            })
            .await
            .map_err(|_| self.closed())?;
        Ok(Compaction {
            cancel,
            rx: rx.shared(),
        })
    }

    pub fn terminal_error(&self) -> Option<RuntimeError> {
        self.error.borrow().clone()
    }

    pub async fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, RuntimeError> {
        self.ask(|tx| Command::Page { after, limit, tx }).await
    }

    pub fn history_path(&self) -> Option<&Path> {
        self.history.as_ref().map(|h| h.path())
    }

    /// Safe to move into blocking reads without retaining the session.
    pub fn history_binding(&self) -> Option<ion_session::sqlite::HistoryBinding> {
        self.history.clone()
    }

    pub async fn name(&self) -> Result<Option<String>, RuntimeError> {
        self.ask(|tx| Command::Name { tx }).await
    }

    pub async fn set_name(&self, name: Option<String>) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetName { name, tx }).await
    }

    pub fn history(&self) -> Result<SqliteHistory, RuntimeError> {
        let binding = self.history.as_ref().ok_or_else(|| {
            RuntimeError::InvalidConfig("history requires a file-backed session".into())
        })?;
        Ok(binding.open()?)
    }

    /// Reads operator evidence, not a workspace path or a model tool grant.
    /// Saved sessions use detached history. In memory, eviction returns
    /// `Io(NotFound)` even though the journal retains the artifact reference.
    pub async fn artifact_slice(
        &self,
        id: ion_session::ArtifactId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, RuntimeError> {
        if let Some(binding) = self.history_binding() {
            return tokio::task::spawn_blocking(move || {
                Ok(binding.open()?.artifact_slice(&id, offset, len)?)
            })
            .await
            .map_err(join_error)?;
        }
        self.ask(|tx| Command::MemoryArtifact {
            id,
            offset,
            len,
            tx,
        })
        .await
    }

    pub(super) fn closed(&self) -> RuntimeError {
        self.terminal_error().unwrap_or(RuntimeError::Closed)
    }

    pub(super) async fn ask<T>(
        &self,
        make: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).await.map_err(|_| self.closed())?;
        rx.await.map_err(|_| self.closed())?
    }
    pub(crate) async fn settle<T: Clone>(&self, mut rx: Settlement<T>) -> Result<T, RuntimeError> {
        loop {
            if let Some(out) = rx.borrow_and_update().as_ref() {
                return out.as_deref().cloned().map_err(Clone::clone);
            }
            rx.changed().await.map_err(|_| self.closed())?;
        }
    }
}
