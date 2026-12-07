use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_core::{
    Authority, Clock, ContextConfig, LiveTail, Record, RecoveryProof, RequestKey, Seq, SessionId,
    SqliteHistory, TurnId,
};
use ion_wire::{ContentPart, Effort, Message, ModelRef, Role};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    Admission, CloseMode, CloseReport, HookPipeline, InterruptReport, ModelProvider, Notice,
    Observer, RuntimeError, RuntimeProfile, RuntimeProfileBuilder, Tool, ToolCatalog, TurnSummary,
    actor::{Command, Control, Reply, SessionActor, Settlement, join_error},
};

#[derive(Clone)]
pub struct Runtime {
    profile: Arc<RuntimeProfile>,
}

impl Runtime {
    pub fn builder(provider: impl ModelProvider + 'static, model: ModelRef) -> RuntimeBuilder {
        RuntimeBuilder(RuntimeProfile::builder(provider, model))
    }

    pub fn new(profile: RuntimeProfile) -> Self {
        Self {
            profile: Arc::new(profile),
        }
    }

    pub fn profile(&self) -> &Arc<RuntimeProfile> {
        &self.profile
    }

    pub async fn open_memory(&self) -> Result<Session, RuntimeError> {
        SessionActor::open(self.profile.clone(), None).await
    }

    pub async fn open_or_create(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        SessionActor::open(self.profile.clone(), Some((path.as_ref().into(), true))).await
    }

    pub async fn open_existing(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        SessionActor::open(self.profile.clone(), Some((path.as_ref().into(), false))).await
    }
}

pub struct RuntimeBuilder(RuntimeProfileBuilder);

impl RuntimeBuilder {
    pub fn system(self, system: Vec<String>) -> Self {
        Self(self.0.system(system))
    }

    pub fn effort(self, effort: Effort) -> Self {
        Self(self.0.effort(effort))
    }

    pub fn max_output(self, max_output: u32) -> Self {
        Self(self.0.max_output(max_output))
    }

    pub fn context(self, context: ContextConfig) -> Self {
        Self(self.0.context(context))
    }

    pub fn compaction(self, policy: crate::CompactionPolicy) -> Self {
        Self(self.0.compaction(policy))
    }

    pub fn compaction_hints(self, hints: bool) -> Self {
        Self(self.0.compaction_hints(hints))
    }

    pub fn context_window(self, tokens: u64) -> Self {
        Self(self.0.context_window(tokens))
    }

    pub fn retry(self, policy: crate::RetryPolicy) -> Self {
        Self(self.0.retry(policy))
    }

    pub fn tools(self, tools: Vec<Arc<dyn Tool>>) -> Self {
        Self(self.0.tools(tools))
    }

    pub fn tool_catalog(self, tools: ToolCatalog) -> Self {
        Self(self.0.tool_catalog(tools))
    }

    pub fn hooks(self, hooks: HookPipeline) -> Self {
        Self(self.0.hooks(hooks))
    }

    pub fn cwd(self, cwd: impl Into<PathBuf>) -> Self {
        Self(self.0.cwd(cwd))
    }

    pub fn clock(self, clock: impl Clock + 'static) -> Self {
        Self(self.0.clock(clock))
    }

    pub fn max_steps(self, max: u64) -> Self {
        Self(self.0.max_steps(max))
    }

    pub fn approval(self, approval: impl crate::Approval + 'static) -> Self {
        Self(self.0.approval(approval))
    }

    pub fn policy_identity(self, id: impl Into<String>) -> Self {
        Self(self.0.policy_identity(id))
    }

    pub fn build(self) -> Result<Runtime, RuntimeError> {
        Ok(Runtime::new(self.0.build()?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub rev: Seq,
    pub active_turn: Option<TurnId>,
    pub operator: bool,
    pub passive: bool,
    pub compacting: bool,
    pub generation: Option<u64>,
    pub live: LiveTail,
}

#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub model: ModelRef,
    pub model_available: bool,
    pub compaction_model: Option<ModelRef>,
    pub compaction_available: bool,
    pub effort: Option<Effort>,
    pub cwd: PathBuf,
    pub context_window: Option<u64>,
    pub context_tokens: Option<u64>,
    pub auto_compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactOutcome {
    Compacted,
    LocalFallback,
    NothingToCompact,
    Cancelled,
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
    fn restore(&self, names: Vec<String>) -> RestoredTools<'_>;
}

pub struct Session {
    pub(crate) restorer: std::sync::Mutex<Option<Arc<dyn RestoreTools>>>,
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) control: mpsc::Sender<Control>,
    pub(crate) error: watch::Receiver<Option<RuntimeError>>,
    pub(crate) catalog: crate::CatalogHandle,
    pub(crate) id: SessionId,
    pub(crate) notices: broadcast::WeakSender<Notice>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) task: JoinHandle<Result<CloseReport, RuntimeError>>,
}

impl Session {
    pub async fn prompt(&self, text: impl Into<String>) -> Result<TurnSummary, RuntimeError> {
        let input = Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text.into())],
        };
        let adm = self.submit(input).await?;
        self.wait(adm.turn()).await
    }

    pub async fn submit(&self, input: Message) -> Result<Admission, RuntimeError> {
        self.ask(|tx| Command::Submit {
            key: None,
            input,
            tx,
        })
        .await
    }

    pub async fn submit_keyed(
        &self,
        key: RequestKey,
        input: Message,
    ) -> Result<Admission, RuntimeError> {
        self.ask(|tx| Command::Submit {
            key: Some(key),
            input,
            tx,
        })
        .await
    }

    /// Runs an explicitly selected tool in an idle session without starting a model turn.
    /// The supplied arguments are exact: a hook can deny the call but cannot rewrite the recorded intent.
    pub async fn run_tool(&self, call: ion_core::OperatorCall) -> Result<Admission, RuntimeError> {
        self.ask(|tx| Command::Operator { call, tx }).await
    }

    pub async fn steer(
        &self,
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
    ) -> Result<Admission, RuntimeError> {
        self.ask(|tx| Command::Steer {
            turn,
            key,
            input,
            tx,
        })
        .await
    }

    pub async fn wait(&self, turn: TurnId) -> Result<TurnSummary, RuntimeError> {
        settle(self.ask(|tx| Command::Wait { turn, tx }).await?).await
    }

    pub async fn interrupt(&self) -> Result<InterruptReport, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.control
            .send(Control::Interrupt(tx))
            .await
            .map_err(|_| self.closed())?;
        rx.await.map_err(|_| self.closed())?
    }

    pub async fn resume(&self, proof: RecoveryProof) -> Result<Option<TurnId>, RuntimeError> {
        let restorer = self
            .restorer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tools = if let Some(restorer) = restorer
            && let Some(auth) = self
                .ask(|tx| Command::PassiveAuthority {
                    proof: Some(proof.clone()),
                    tx,
                })
                .await?
        {
            restorer
                .restore(auth.tools().iter().map(|t| t.name.clone()).collect())
                .await?
        } else {
            Vec::new()
        };
        self.ask(|tx| Command::Resume { proof, tools, tx }).await
    }

    /// Returns the authority that must be restored to resume unfinished model work.
    pub async fn passive_authority(&self) -> Result<Option<Authority>, RuntimeError> {
        self.ask(|tx| Command::PassiveAuthority { proof: None, tx })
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

    /// Looks up dynamic registrations only on explicit model recovery. The actor
    /// rechecks the proof and verifies the resulting authority before dispatch.
    pub fn set_tool_restorer(&self, restorer: Arc<dyn RestoreTools>) {
        *self.restorer.lock().unwrap_or_else(|e| e.into_inner()) = Some(restorer);
    }

    pub fn stage_tools(&self, tools: ToolCatalog) {
        self.catalog.stage(tools);
    }

    pub fn catalog(&self) -> &crate::CatalogHandle {
        &self.catalog
    }

    pub async fn status(&self) -> Result<(Seq, Option<TurnId>), RuntimeError> {
        let status = self.status_detail().await?;
        Ok((status.rev, status.active_turn))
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
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetModel {
            provider,
            model,
            context_window,
            effort,
            tx,
        })
        .await
    }

    /// Replaces credentials/transport without recording a model selection or changing effort.
    pub async fn reload_provider(
        &self,
        expected: ModelRef,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::ReloadProvider {
            expected,
            provider,
            tx,
        })
        .await
    }

    pub async fn set_compaction_provider(
        &self,
        summarizer: Option<(Arc<dyn ModelProvider>, ModelRef)>,
    ) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::SetCompactionProvider { summarizer, tx })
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
        self.path.as_deref()
    }

    /// Reads the startup binding from the journal held by this session's writer lease.
    pub async fn reopen_state(&self) -> Result<ion_core::sqlite::ReopenState, RuntimeError> {
        self.ask(|tx| Command::ReopenState { tx }).await
    }

    pub fn history(&self) -> Result<SqliteHistory, RuntimeError> {
        let path = self.path.as_ref().ok_or_else(|| {
            RuntimeError::InvalidConfig("history requires a file-backed session".into())
        })?;
        Ok(SqliteHistory::open(path)?)
    }

    /// Reads captured bytes through detached history for saved sessions.
    pub async fn artifact_slice(
        &self,
        id: ion_core::ArtifactId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, RuntimeError> {
        if let Some(path) = self.path.clone() {
            return tokio::task::spawn_blocking(move || {
                Ok(SqliteHistory::open(path)?.artifact_slice(&id, offset, len)?)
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
}

async fn settle(mut rx: Settlement) -> Result<TurnSummary, RuntimeError> {
    loop {
        if let Some(out) = rx.borrow_and_update().as_ref() {
            return out.clone();
        }
        rx.changed().await.map_err(|_| RuntimeError::Closed)?;
    }
}
