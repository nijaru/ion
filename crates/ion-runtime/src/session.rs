use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_core::{
    Clock, ContextConfig, Record, RecoveryProof, RequestKey, Seq, SqliteHistory, TurnId,
};
use ion_wire::{ContentPart, Effort, Message, ModelRef, Role};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    Admission, CloseMode, CloseReport, HookPipeline, InterruptReport, ModelProvider, Notice,
    Observer, RuntimeError, RuntimeProfile, RuntimeProfileBuilder, Tool, ToolCatalog, TurnSummary,
    actor::{Command, Reply, SessionActor, Settlement, join_error},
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

    pub fn build(self) -> Result<Runtime, RuntimeError> {
        Ok(Runtime::new(self.0.build()?))
    }
}

pub struct Session {
    pub(crate) tx: mpsc::Sender<Command>,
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
        self.ask(|tx| Command::Interrupt { tx }).await
    }

    pub async fn resume(&self, proof: RecoveryProof) -> Result<Option<TurnId>, RuntimeError> {
        self.ask(|tx| Command::Resume { proof, tx }).await
    }

    pub fn observe(&self) -> Observer {
        Observer(match self.notices.upgrade() {
            Some(tx) => tx.subscribe(),
            None => broadcast::channel(1).1,
        })
    }

    pub async fn status(&self) -> Result<(Seq, Option<TurnId>), RuntimeError> {
        self.ask(|tx| Command::Status { tx }).await
    }

    pub async fn page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, RuntimeError> {
        self.ask(|tx| Command::Page { after, limit, tx }).await
    }

    pub fn history_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn history(&self) -> Result<SqliteHistory, RuntimeError> {
        let path = self.path.as_ref().ok_or_else(|| {
            RuntimeError::InvalidConfig("history requires a file-backed session".into())
        })?;
        Ok(SqliteHistory::open(path)?)
    }

    pub async fn close(self) -> Result<CloseReport, RuntimeError> {
        self.close_with(CloseMode::Drain).await
    }

    pub async fn close_with(self, mode: CloseMode) -> Result<CloseReport, RuntimeError> {
        let _ = self.tx.send(Command::Close(mode)).await;
        let report = self.task.await.map_err(join_error)?;
        drop(self.tx);
        report
    }

    /// Drain until the caller loses its connection, then stop and join the turn.
    pub async fn drain_until(
        self,
        disconnected: impl Future<Output = ()>,
    ) -> Result<CloseReport, RuntimeError> {
        let tx = self.tx.clone();
        let close = self.close_with(CloseMode::Drain);
        tokio::pin!(close);
        tokio::select! {
            biased;
            report = &mut close => report,
            () = disconnected => {
                let _ = tx.send(Command::Close(CloseMode::StopAndJoin)).await;
                close.await
            }
        }
    }

    async fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)?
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
