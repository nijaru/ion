mod steering;
pub(crate) use steering::Steering;
pub use steering::SteeringDraft;
mod client;
pub use client::SessionClient;
mod follow_up;
pub use follow_up::FollowUp;
pub(crate) use follow_up::FollowUps;
mod run;
pub use run::Run;
mod status;
pub use status::{
    Admission, CloseMode, CloseReport, CommandDisposition, CommandSettlement, CompactOutcome,
    InterruptReport, ReceiptStatus, SessionSettings, SessionStatus, TurnSummary,
};
use std::{path::Path, sync::Arc};

use ion_ai::{Effort, ModelRef};
use ion_session::Authority;
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelProvider, RuntimeBuilder, RuntimeError, RuntimeProfile, Tool, ToolCatalog,
    actor::{
        SessionActor, Source,
        command::{Command, Reconfigure},
        join_error,
    },
};

#[derive(Clone)]
pub struct Runtime {
    profile: Arc<RuntimeProfile>,
}

impl Runtime {
    pub fn builder(provider: impl ModelProvider + 'static, model: ModelRef) -> RuntimeBuilder {
        RuntimeBuilder::new(crate::ExecutionBackend::Model(Arc::new(provider)), model)
    }

    pub fn new(profile: RuntimeProfile) -> Self {
        Self {
            profile: Arc::new(profile.bind_tools()),
        }
    }

    /// Explicitly connect independent roots. Only runs with a listening
    /// tool participate; sharing providers or a runtime alone does not opt in.
    pub fn with_agent_group(mut self, group: crate::AgentGroup) -> Self {
        Arc::make_mut(&mut self.profile).peer_group = Some(group);
        self
    }

    async fn open(
        &self,
        source: Source,
        id: Option<ion_session::SessionId>,
    ) -> Result<Session, RuntimeError> {
        SessionActor::open(
            self.profile.clone(),
            source,
            id,
            self.profile.peer_group.clone().unwrap_or_default(),
        )
        .await
    }

    pub fn with_tool_restorer(mut self, restorer: Arc<dyn RestoreTools>) -> Self {
        Arc::make_mut(&mut self.profile).restorer = Some(restorer);
        self
    }

    pub fn profile(&self) -> &Arc<RuntimeProfile> {
        &self.profile
    }

    pub async fn open_memory(&self) -> Result<Session, RuntimeError> {
        self.open(Source::Memory(vec![]), None).await
    }

    /// Create a new journal exclusively, even if an existing session has no turns.
    pub async fn open_new(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        self.open(Source::New(path.as_ref().into()), None).await
    }

    /// Create a new journal exclusively with an explicit session identity.
    pub async fn open_new_with_id(
        &self,
        path: impl AsRef<Path>,
        id: ion_session::SessionId,
    ) -> Result<Session, RuntimeError> {
        self.open(Source::New(path.as_ref().into()), Some(id)).await
    }

    pub async fn open_or_create(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        self.open(Source::Either(path.as_ref().into()), None).await
    }

    pub async fn open_existing(&self, path: impl AsRef<Path>) -> Result<Session, RuntimeError> {
        self.open(Source::Existing(path.as_ref().into()), None)
            .await
    }

    /// Verify a detached selection against the leased journal, not the path.
    /// On verification failure, join the owner before reporting either error.
    pub async fn open_expected(
        &self,
        path: impl AsRef<Path>,
        expected: &ion_session::sqlite::ReopenIdentity,
    ) -> Result<Session, RuntimeError> {
        let session = self.open_existing(path).await?;
        let primary = match session.reopen_state().await {
            Ok(state) if state.identity() == *expected => return Ok(session),
            Ok(_) => RuntimeError::SessionChanged,
            Err(err) => err,
        };
        let cleanup = match session.close_with(CloseMode::StopAndJoin).await {
            Ok(report) if report.cleanup_errors.is_empty() => return Err(primary),
            Ok(report) => std::io::Error::other(report.cleanup_errors.join("\n")).into(),
            Err(err) => err,
        };
        Err(RuntimeError::with_cleanup(Some(primary), cleanup))
    }
}

pub struct Compaction {
    cancel: tokio_util::sync::CancellationToken,
    rx: futures_util::future::Shared<oneshot::Receiver<Result<CompactOutcome, RuntimeError>>>,
}

impl Compaction {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Observing completion in one view leaves the same receipt for other waiters.
    pub async fn wait(&self) -> Result<CompactOutcome, RuntimeError> {
        self.rx.clone().await.map_err(|_| RuntimeError::Closed)?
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
    /// Remove names, then install registrations over the staged or active catalog.
    Patch {
        remove: Vec<String>,
        install: ToolCatalog,
    },
}

/// Unique lifecycle and runtime configuration authority for a native session.
/// Dropping the owner requests shutdown. Await close to observe cleanup.
pub struct Session {
    pub(crate) client: Arc<SessionClient>,
    pub(crate) shutdown: watch::Sender<Option<CloseMode>>,
    pub(crate) catalog: crate::CatalogHandle,
    pub(crate) task: JoinHandle<Result<CloseReport, RuntimeError>>,
}

impl std::ops::Deref for Session {
    type Target = SessionClient;

    fn deref(&self) -> &SessionClient {
        &self.client
    }
}

impl Session {
    /// Share interaction without sharing authority to close or reconfigure the runtime.
    pub fn client(&self) -> Arc<SessionClient> {
        Arc::clone(&self.client)
    }

    /// Reads the startup binding from the journal held by this session's writer lease.
    pub async fn reopen_state(&self) -> Result<ion_session::sqlite::ReopenState, RuntimeError> {
        self.ask(|tx| Command::ReopenState { tx }).await
    }

    /// Returns the authority that must be restored to resume unfinished model work.
    pub async fn passive_authority(&self) -> Result<Option<Authority>, RuntimeError> {
        self.ask(|tx| Command::PassiveAuthority { tx }).await
    }

    pub fn stage_tools(&self, tools: ToolCatalog) {
        self.catalog.replace(tools);
    }

    pub fn catalog(&self) -> &crate::CatalogHandle {
        &self.catalog
    }

    async fn reconfigure(&self, change: Reconfigure) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::Reconfigure { change, tx }).await
    }

    /// Only the supervisor holds this session while recovery joins. Replace
    /// the restricted catalog, including its staging ceiling, as a unit.
    pub(crate) async fn prepare_assignment(
        &mut self,
        profile: Arc<RuntimeProfile>,
    ) -> Result<(), RuntimeError> {
        let catalog = crate::CatalogHandle::restricted(profile.tools.clone());
        self.reconfigure(Reconfigure::Assignment(profile, catalog.clone()))
            .await?;
        self.catalog = catalog;
        Ok(())
    }

    /// Preview bounded public context from the settled working set, excluding private commands.
    pub async fn handoff_excerpt(&self) -> Result<Option<String>, RuntimeError> {
        self.ask(|tx| Command::HandoffExcerpt { tx }).await
    }

    /// Commit an explicit destination and optional approved context to a fresh journal.
    /// Does not start work or inherit a peer session.
    pub async fn begin_conversation(&self, excerpt: Option<String>) -> Result<(), RuntimeError> {
        self.ask(|tx| Command::BeginConversation { excerpt, tx })
            .await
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
        self.set_backend(
            crate::ExecutionBackend::Model(provider),
            model,
            context_window,
            effort,
            tools,
        )
        .await
    }

    /// Select a route at an idle boundary. Peer setup is lazy, before the next prompt.
    pub async fn set_backend(
        &self,
        backend: crate::ExecutionBackend,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<Effort>,
        tools: Option<ToolUpdate>,
    ) -> Result<(), RuntimeError> {
        self.reconfigure(Reconfigure::Model {
            backend,
            model,
            context_window,
            effort,
            tools,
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
        self.refresh_providers_with_tools(active, summary, None)
            .await
    }

    /// Install credential-dependent capabilities with the model clients.
    /// Recovery still requires an exact match to the recorded authority.
    pub async fn refresh_providers_with_tools(
        &self,
        active: Option<(Arc<dyn ModelProvider>, ModelRef)>,
        summary: Option<(Arc<dyn ModelProvider>, ModelRef)>,
        tools: Option<ToolUpdate>,
    ) -> Result<(), RuntimeError> {
        self.reconfigure(Reconfigure::Providers {
            active,
            summary,
            tools,
        })
        .await
    }

    /// Replace a root session's idle runtime configuration without rebinding its model or cwd.
    pub async fn reload_profile(&self, profile: Arc<RuntimeProfile>) -> Result<(), RuntimeError> {
        let profile = Arc::new(Arc::unwrap_or_clone(profile).bind_tools());
        self.reconfigure(Reconfigure::Reload(profile)).await
    }

    /// Atomically update an idle root session's catalog.
    pub async fn update_tools(&self, tools: ToolUpdate) -> Result<(), RuntimeError> {
        self.reconfigure(Reconfigure::Update(tools)).await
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
        self.reconfigure(Reconfigure::Tools { tools, enabled })
            .await
    }

    /// Start shutdown before waiting on unrelated host cleanup. This is a
    /// request, not settlement: the owner must still await close. A stop
    /// supersedes a drain, never the reverse.
    pub fn request_close(&self, mode: CloseMode) {
        self.shutdown
            .send_if_modified(|state| match (*state, mode) {
                (None, _) | (Some(CloseMode::Drain), CloseMode::StopAndJoin) => {
                    *state = Some(mode);
                    true
                }
                _ => false,
            });
    }

    pub async fn close(self) -> Result<CloseReport, RuntimeError> {
        self.close_with(CloseMode::Drain).await
    }

    /// Close ordinary admission and join the actor. Dropping this future
    /// requests stop-and-join even if clients still hold interaction handles.
    pub async fn close_with(self, mode: CloseMode) -> Result<CloseReport, RuntimeError> {
        self.request_close(mode);
        self.task.await.map_err(join_error)?
    }

    /// Drain until the caller loses its connection, then stop and join the turn.
    pub async fn drain_until(
        mut self,
        disconnected: impl Future<Output = ()>,
    ) -> Result<CloseReport, RuntimeError> {
        self.request_close(CloseMode::Drain);
        tokio::select! {
            biased;
            report = &mut self.task => report,
            () = disconnected => {
                self.request_close(CloseMode::StopAndJoin);
                self.task.await
            }
        }
        .map_err(join_error)?
    }
}
