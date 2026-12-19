mod follow_up;
pub use follow_up::FollowUp;
pub(crate) use follow_up::FollowUps;
mod run;
pub use run::Run;
mod status;
pub use status::{
    Admission, CloseMode, CloseReport, CompactOutcome, InterruptReport, ReceiptStatus,
    SessionSettings, SessionStatus, TurnSummary,
};
use std::{path::Path, sync::Arc};

use ion_ai::{ContentPart, Effort, Message, ModelRef, Role};
use ion_session::{
    Authority, ExecutionId, Record, RequestKey, Seq, SessionId, SqliteHistory, TurnId,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelProvider, Notice, Observer, RuntimeBuilder, RuntimeError, RuntimeProfile, Tool,
    ToolCatalog,
    actor::{
        Disk, SessionActor,
        command::{Command, Control, Reply, Settlement},
        join_error,
    },
};

#[derive(Clone)]
pub struct Runtime {
    profile: Arc<RuntimeProfile>,
}

impl Runtime {
    pub fn builder(provider: impl ModelProvider + 'static, model: ModelRef) -> RuntimeBuilder {
        RuntimeBuilder::new(provider, model)
    }

    pub fn new(profile: RuntimeProfile) -> Self {
        Self {
            profile: Arc::new(profile.bind_tools()),
        }
    }

    pub fn with_tool_restorer(mut self, restorer: Arc<dyn RestoreTools>) -> Self {
        Arc::make_mut(&mut self.profile).restorer = Some(restorer);
        self
    }

    pub fn profile(&self) -> &Arc<RuntimeProfile> {
        &self.profile
    }

    pub async fn open_memory(&self) -> Result<Session, RuntimeError> {
        SessionActor::open(self.profile.clone(), None).await
    }

    /// Create a new journal exclusively, even if an existing session has no turns.
    pub async fn open_new(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        SessionActor::open(self.profile.clone(), Some(Disk::New(path.as_ref().into()))).await
    }

    pub async fn open_or_create(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        SessionActor::open(
            self.profile.clone(),
            Some(Disk::Either(path.as_ref().into())),
        )
        .await
    }

    pub async fn open_existing(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        SessionActor::open(
            self.profile.clone(),
            Some(Disk::Existing(path.as_ref().into())),
        )
        .await
    }
}

pub struct Compaction {
    cancel: tokio_util::sync::CancellationToken,
    rx: oneshot::Receiver<Result<CompactOutcome, RuntimeError>>,
}

impl Compaction {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub async fn wait(&mut self) -> Result<CompactOutcome, RuntimeError> {
        (&mut self.rx).await.map_err(|_| RuntimeError::Closed)?
    }
}

pub type RestoredTools<'a> = std::pin::Pin<
    Box<dyn Future<Output = Result<Vec<Arc<dyn Tool>>, crate::ToolError>> + Send + 'a>,
>;

pub trait RestoreTools: Send + Sync {
    /// Discovery can itself start processes before restored tools are authorized.
    fn supports_policy(&self, policy: &crate::Policy) -> bool {
        policy.permissions == crate::HostPermissions::Unsandboxed
    }

    /// On cancellation, stop discovery and join any owned work before returning.
    fn restore(&self, names: Vec<String>, cancel: CancellationToken) -> RestoredTools<'_>;
}

pub enum ToolUpdate {
    Replace(ToolCatalog, Option<Arc<dyn RestoreTools>>),
    Overlay(ToolCatalog),
}

pub struct Session {
    pub(crate) follow_ups: Arc<FollowUps>,
    pub(crate) port: crate::actor::Port,
    pub(crate) active: watch::Receiver<Option<TurnId>>,
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) control: mpsc::Sender<Control>,
    pub(crate) interrupt: std::sync::Mutex<Option<Settlement<InterruptReport>>>,
    pub(crate) error: watch::Receiver<Option<RuntimeError>>,
    pub(crate) catalog: crate::CatalogHandle,
    pub(crate) id: SessionId,
    pub(crate) notices: broadcast::WeakSender<Notice>,
    pub(crate) history: Option<ion_session::sqlite::HistoryBinding>,
    pub(crate) task: JoinHandle<Result<CloseReport, RuntimeError>>,
}

impl Session {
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
        self.admit(None, None, input, None).await?.into_run()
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
        self.admit(None, Some(key), input, None).await
    }

    /// Cancellation prevents fresh admission, but never hides an existing receipt.
    pub async fn submit_guarded(
        &self,
        key: Option<RequestKey>,
        input: Message,
        cancel: CancellationToken,
    ) -> Result<Admission, RuntimeError> {
        self.admit(None, key, input, Some(cancel)).await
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
        self.admit(Some(turn), key, input, None).await
    }

    pub(crate) async fn admit(
        &self,
        target: Option<TurnId>,
        key: Option<RequestKey>,
        input: Message,
        guard: Option<CancellationToken>,
    ) -> Result<Admission, RuntimeError> {
        self.ask(|tx| Command::Input {
            target,
            guard,
            key,
            input,
            tx: crate::actor::command::AdmissionReply::Direct(tx),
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
                // At most one interrupt is outstanding; close consumes Session.
                self.control
                    .try_send(Control::Interrupt(tx))
                    .map_err(|err| match err {
                        mpsc::error::TrySendError::Closed(_) => self.closed(),
                        mpsc::error::TrySendError::Full(_) => {
                            ion_session::MachineError::InvalidEvent(
                                "interrupt control slot already occupied".into(),
                            )
                            .into()
                        }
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
            tx: crate::actor::command::AdmissionReply::Direct(tx),
        })
        .await
    }

    /// Returns the authority that must be restored to resume unfinished model work.
    pub async fn passive_authority(&self) -> Result<Option<Authority>, RuntimeError> {
        self.ask(|tx| Command::PassiveAuthority { tx }).await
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

    pub fn stage_tools(&self, tools: ToolCatalog) {
        self.catalog.replace(tools);
    }

    pub fn catalog(&self) -> &crate::CatalogHandle {
        &self.catalog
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

    /// Records an explicit idle selection before using the new model.
    pub async fn set_model(
        &self,
        provider: Arc<dyn ModelProvider>,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<Effort>,
        tools: Option<ToolUpdate>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetModel {
            provider,
            model,
            context_window,
            effort,
            tools,
            tx,
        })
        .await
    }

    /// Refresh credentials for the selected routes together, without changing
    /// model selection, tools or effort. Omitted routes are left untouched.
    pub async fn refresh_providers(
        &self,
        active: Option<(Arc<dyn ModelProvider>, ModelRef)>,
        summary: Option<(Arc<dyn ModelProvider>, ModelRef)>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::RefreshProviders {
            active,
            summary,
            tx,
        })
        .await
    }

    pub async fn set_compaction_provider(
        &self,
        summarizer: Option<(Arc<dyn ModelProvider>, ModelRef)>,
        tools: Option<ToolUpdate>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetCompactionProvider {
            summarizer,
            tools,
            tx,
        })
        .await
    }

    /// Replace a root session's idle runtime configuration without rebinding its model or cwd.
    pub async fn reload_profile(&self, profile: Arc<RuntimeProfile>) -> Result<(), RuntimeError> {
        let profile = Arc::new(Arc::unwrap_or_clone(profile).bind_tools());
        self.ask(|tx| Command::ReloadProfile { profile, tx }).await
    }

    /// Change a tool at an idle boundary without reloading workspace files or other registrations.
    pub async fn set_tool_enabled(
        &self,
        tool: Arc<dyn Tool>,
        enabled: bool,
    ) -> Result<(), RuntimeError> {
        self.set_tools_enabled(vec![tool], enabled).await
    }

    /// Install the entire group at one idle boundary, or leave the catalog unchanged.
    pub async fn set_tools_enabled(
        &self,
        tools: Vec<Arc<dyn Tool>>,
        enabled: bool,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetToolsEnabled { tools, enabled, tx })
            .await
    }

    pub async fn set_auto_compact(&self, enabled: bool) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetAutoCompact { enabled, tx }).await
    }

    pub async fn set_effort(&self, effort: Option<Effort>) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetEffort { effort, tx }).await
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
        Ok(Compaction { cancel, rx })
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

    /// Reads the startup binding from the journal held by this session's writer lease.
    pub async fn reopen_state(&self) -> Result<ion_session::sqlite::ReopenState, RuntimeError> {
        self.ask(|tx| Command::ReopenState { tx }).await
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

    pub async fn close(self) -> Result<CloseReport, RuntimeError> {
        self.close_with(CloseMode::Drain).await
    }

    pub async fn close_with(self, mode: CloseMode) -> Result<CloseReport, RuntimeError> {
        let _ = self.control.send(Control::Close(mode)).await;
        let report = self.task.await.map_err(join_error)?;
        drop(self.tx);
        report
    }

    /// Drain until the caller loses its connection, then stop and join the turn.
    pub async fn drain_until(
        self,
        disconnected: impl Future<Output = ()>,
    ) -> Result<CloseReport, RuntimeError> {
        let tx = self.control.clone();
        let close = self.close_with(CloseMode::Drain);
        tokio::pin!(close);
        tokio::select! {
            biased;
            report = &mut close => report,
            () = disconnected => {
                let _ = tx.send(Control::Close(CloseMode::StopAndJoin)).await;
                close.await
            }
        }
    }

    fn closed(&self) -> RuntimeError {
        self.terminal_error().unwrap_or(RuntimeError::Closed)
    }

    async fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T, RuntimeError> {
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
