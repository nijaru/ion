//! Retained blocking preflight and prepare-before-publish binding replacement.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use ion_ai::{ModelRef, Reasoning};
use ion_core::{Agent, ContextPosition, ForkPoint, Session};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{
    Application, ApplicationRuntime, CommandCatalog, QuestionCustody, Resources, SessionCatalog,
    SessionControl, preparation::Preparation,
};

/// Writer acquisition for a new binding, or an existing writer transferred
/// from an earlier retained acquisition. Creating a Session requires preflight.
pub enum SessionTarget {
    Create(PathBuf),
    /// A native journal retained only by this process, with no catalog entry.
    InMemory,
    Open {
        path: PathBuf,
        expected_id: Option<uuid::Uuid>,
    },
    /// Compare the saved model after acquiring the writer when preflight
    /// resolved a route from an earlier snapshot.
    OpenAtModel {
        path: PathBuf,
        expected_id: uuid::Uuid,
        expected_model: Option<ModelRef>,
    },
    OpenOrCreate(PathBuf),
    /// Reuse an already validated writer. Acquisition still checks workspace.
    Acquired(Arc<Session>),
}

impl SessionTarget {
    pub(crate) fn is_persisted(&self) -> bool {
        match self {
            Self::InMemory => false,
            Self::Acquired(session) => session.is_persisted(),
            _ => true,
        }
    }

    pub(crate) fn create_bound(
        self,
        cwd: Option<&Path>,
        selection: ion_core::ToolSelection,
        model: ModelRef,
        reasoning: Reasoning,
    ) -> Result<Session> {
        match self {
            Self::Create(path) => Ok(Session::create_bound(
                path, cwd, selection, model, reasoning,
            )?),
            Self::InMemory => Ok(Session::in_memory_bound(cwd, selection, model, reasoning)?),
            _ => anyhow::bail!("only a fresh Session target can be seeded"),
        }
    }

    /// Acquire on a retained blocking worker. A caller can inspect the opened
    /// Session and transfer it into setup without replaying the journal again.
    pub fn prepare(
        self,
        cwd: Option<PathBuf>,
        stop: CancellationToken,
    ) -> SetupPreparation<Arc<Session>> {
        SetupPreparation::start(stop, move |stop| {
            let session = self.acquire(cwd.as_deref())?;
            check_stop(&stop)?;
            Ok(session)
        })
    }

    pub(crate) fn acquire(self, cwd: Option<&Path>) -> Result<Arc<Session>> {
        let (session, expected_id) = match self {
            Self::Create(path) => (Arc::new(Session::create(path, cwd)?), None),
            Self::InMemory => (Arc::new(Session::in_memory(cwd)?), None),
            Self::Open { path, expected_id } => (Arc::new(Session::open(path)?), expected_id),
            Self::OpenAtModel {
                path,
                expected_id,
                expected_model,
            } => {
                let session = Self::Open {
                    path,
                    expected_id: Some(expected_id),
                }
                .acquire(cwd)?;
                ensure!(
                    session.model_preference()? == expected_model,
                    "saved Session model changed during startup; reopen it to use the current model"
                );
                return Ok(session);
            }
            Self::OpenOrCreate(path) if path.try_exists()? => {
                (Arc::new(Session::open(path)?), None)
            }
            Self::OpenOrCreate(path) => (Arc::new(Session::create(path, cwd)?), None),
            Self::Acquired(session) => (session, None),
        };
        ensure!(
            session.cwd() == cwd && expected_id.is_none_or(|id| session.id() == id),
            "saved Session identity or working directory changed during startup; reopen it explicitly"
        );
        Ok(session)
    }
}

#[derive(Default)]
pub struct SessionOptions {
    pub reasoning: Option<Reasoning>,
    pub questions: Option<QuestionCustody>,
}

/// Configuration, not execution. Consume this to create the sole control owner.
pub struct SessionSetup {
    pub(crate) initial_completion_delivery: crate::CompletionDelivery,
    application: Arc<dyn Application>,
    pub(crate) catalog: SessionCatalog,
    pub(crate) session: Arc<Session>,
    pub(crate) runtime: ApplicationRuntime,
    pub(crate) resources: Resources,
    pub(crate) commands: CommandCatalog,
    pub(crate) questions: Option<Arc<QuestionCustody>>,
    retirements: crate::SessionRetirements,
    shared_retirements: bool,
}

struct PreparedBinding {
    resources: Resources,
    commands: CommandCatalog,
    runtime: ApplicationRuntime,
}

/// Owned request; starting it does not borrow the Controller until completion.
#[derive(Debug)]
pub enum BindingChange {
    ReloadResources,
    SelectModel(ModelRef),
    SelectPlanModel(crate::ChatGptModel),
    SelectReasoning(Reasoning),
    SetName(Option<String>),
    NewSession,
    CloneSession,
    ForkSession(ForkPoint),
    NavigateContext {
        expected: ContextPosition,
        head_entry: u64,
    },
    SwitchSession {
        path: PathBuf,
        expected_id: Option<uuid::Uuid>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BindingOperationId(pub uuid::Uuid);

#[derive(Debug, Clone, Serialize)]
pub enum BindingResult {
    ResourcesReloaded,
    ModelSelected {
        adjusted_reasoning: Option<Reasoning>,
    },
    ReasoningSelected {
        reasoning: Reasoning,
    },
    SessionNamed {
        name: Option<String>,
    },
    SessionCreated {
        unavailable_default: Option<ModelRef>,
    },
    SessionCloned {
        session_id: String,
    },
    SessionForked {
        session_id: String,
    },
    ContextNavigated(ContextPosition),
    SessionSwitched {
        diagnostics: Vec<String>,
    },
}

/// The sole bounded result slot, consumed by SDK join or ControlUpdate delivery.
#[derive(Debug)]
pub struct BindingFinished {
    pub operation: BindingOperationId,
    pub result: Result<BindingResult>,
    pub stop_requested: bool,
}

pub(crate) enum BindingWork {
    Running {
        operation: BindingOperationId,
        work: Preparation<BindingDelta>,
        launch: Option<BindingLaunch>,
    },
    Finished(BindingFinished),
}

impl BindingWork {
    pub(crate) fn operation(&self) -> BindingOperationId {
        match self {
            Self::Running { operation, .. } => *operation,
            Self::Finished(finished) => finished.operation,
        }
    }
    pub(crate) fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }
    pub(crate) fn request_stop(&self) {
        if let Self::Running { work, .. } = self {
            work.request_stop();
        }
    }
    pub(crate) fn is_stopped(&self) -> bool {
        match self {
            Self::Running { work, .. } => work.is_stopped(),
            Self::Finished(finished) => finished.stop_requested,
        }
    }
    pub(crate) async fn join(&mut self) -> Result<BindingDelta> {
        match self {
            Self::Running { work, launch, .. } => {
                if let Some(pending) = launch.as_ref() {
                    for retirement in &pending.retirements {
                        // Readiness is physical completion, not success of an
                        // unrelated historical read. The scope retains errors
                        // for final cleanup rather than poisoning every switch.
                        let _ = retirement.join().await;
                    }
                }
                if let Some(BindingLaunch { source, change, .. }) = launch.take() {
                    source.launch(change, work);
                }
                work.join().await
            }
            Self::Finished(_) => unreachable!("only running bindings are driven"),
        }
    }
}

// No Session registry owns this outcome: it may itself retain the same Session.
// Registering it as SessionIo would create Session -> outcome -> Session custody.
pub(crate) struct BindingDelta {
    prepared: PreparedChange,
    result: BindingResult,
}

enum PreparedChange {
    Resources(Resources, CommandCatalog),
    Runtime(ApplicationRuntime, CommandCatalog),
    Preference,
    Replacement(Arc<Session>, PreparedBinding),
    Switch(Box<PreparedSwitch>),
}

struct PreparedSwitch {
    session: Arc<Session>,
    expected_model: Option<ModelRef>,
    prepared: PreparedBinding,
    workspace: Option<(Arc<dyn Application>, SessionCatalog)>,
}

pub(crate) struct BindingLaunch {
    source: BindingSource,
    change: BindingChange,
    retirements: Vec<ion_core::SessionRetirement>,
}

struct BindingSource {
    application: Arc<dyn Application>,
    catalog: SessionCatalog,
    session: Arc<Session>,
    runtime: ApplicationRuntime,
    questions: Option<Arc<QuestionCustody>>,
    background: Option<Arc<crate::BackgroundOwner>>,
    retirements: crate::SessionRetirements,
}

/// Retained, owned setup for async application callers. Its actual blocking
/// worker and outcome live outside the Session registry: a setup can itself
/// retain that Session without creating a registry/outcome ownership cycle.
/// Setup observes the supplied parent token, but local Stop and drop act only
/// on the child scope owned by this handle.
#[must_use = "retain setup preparation and join its outcome"]
pub struct SetupPreparation<T = SessionSetup> {
    work: Preparation<T>,
}
impl<T: Send + 'static> SetupPreparation<T> {
    pub(crate) fn start(
        parent: CancellationToken,
        work: impl FnOnce(CancellationToken) -> Result<T> + Send + 'static,
    ) -> Self {
        Self {
            work: Preparation::start_blocking(parent.child_token(), move |stop| {
                check_stop(&stop)?;
                work(stop)
            }),
        }
    }

    /// Cooperative intent, not proof that an in-flight native write stopped.
    pub fn request_stop(&self) {
        self.work.request_stop();
    }

    /// Abandoning this borrowed wait retains the actual worker and its outcome.
    pub async fn join(&mut self) -> Result<T> {
        self.work.join().await
    }
}

impl SessionSetup {
    /// Acquire the writer and assemble a custom application binding on the
    /// same retained worker. A failed setup releases the unopened execution
    /// scope before reporting its error; no control has admitted work yet.
    pub fn open(
        target: SessionTarget,
        catalog: SessionCatalog,
        application: Arc<dyn Application>,
        model: Option<ModelRef>,
        options: SessionOptions,
        stop: CancellationToken,
    ) -> SetupPreparation {
        SetupPreparation::start(stop, move |stop| {
            let session = target.acquire(catalog.cwd())?;
            check_stop(&stop)?;
            Self::new(
                session,
                catalog,
                application,
                model.as_ref(),
                options.reasoning,
                options.questions,
            )
        })
    }

    /// Initial receiving policy; live changes belong to SessionControl.
    pub fn with_completion_delivery(mut self, delivery: crate::CompletionDelivery) -> Self {
        self.initial_completion_delivery = delivery;
        self
    }

    /// Explicit blocking construction for offline factories and blocking workers.
    /// An omitted model restores the Session preference, then the application's
    /// default for a fresh Session. Omitted reasoning preserves its saved value;
    /// the current adapter checks compatibility before model work.
    pub fn new(
        session: Arc<Session>,
        catalog: SessionCatalog,
        application: Arc<dyn Application>,
        model: Option<&ModelRef>,
        reasoning: Option<Reasoning>,
        questions: Option<QuestionCustody>,
    ) -> Result<Self> {
        let questions = questions.map(Arc::new);
        let cwd = session.cwd();
        let saved = if model.is_none() {
            session.model_preference()?
        } else {
            None
        };
        let resources = application.resources(cwd)?;
        let runtime = match &saved {
            Some(saved) => application.restore_runtime(cwd, saved, questions.clone())?,
            None => application.runtime(cwd, model, questions.clone())?,
        };
        validate_model(&runtime, model.or(saved.as_ref()))?;
        Self::from_prepared(
            session,
            catalog,
            application,
            resources,
            runtime,
            reasoning,
            questions,
        )
    }

    /// Explicit blocking completion of a preflighted application recipe.
    pub(crate) fn from_prepared(
        session: Arc<Session>,
        catalog: SessionCatalog,
        application: Arc<dyn Application>,
        resources: Resources,
        runtime: ApplicationRuntime,
        reasoning: Option<Reasoning>,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<Self> {
        ensure!(
            catalog.cwd() == session.cwd(),
            "catalog and Session working directories differ"
        );
        let commands = application.commands(session.cwd())?;
        // Only an explicit change must validate here. Restoring a Session
        // must not hide history if its saved effort no longer fits the route.
        if let Some(reasoning) = reasoning {
            runtime.agent.select_reasoning(&session, reasoning)?;
        }
        let retirements = application.session_retirements();
        let shared_retirements = retirements.is_some();
        let retirements = retirements.unwrap_or_default();
        retirements.register(&session)?;
        Ok(Self {
            retirements,
            shared_retirements,
            initial_completion_delivery: crate::CompletionDelivery::Inbox,
            application,
            catalog,
            session,
            runtime,
            resources,
            commands,
            questions,
        })
    }

    pub(crate) fn mcp_tools(&self) -> Option<Arc<crate::McpTools>> {
        self.application.mcp_tools()
    }

    /// Retain this outside control, release all Session/read capabilities, then
    /// join it after control shutdown to finish actual native Store destruction.
    pub fn retirements(&self) -> crate::SessionRetirements {
        self.retirements.clone()
    }

    pub(crate) fn has_shared_retirements(&self) -> bool {
        self.shared_retirements || self.owner().is_some()
    }

    pub fn owner(&self) -> Option<Arc<crate::ApplicationOwner>> {
        self.application.owner()
    }
    pub fn background(&self) -> Option<Arc<crate::BackgroundOwner>> {
        self.owner().map(|owner| owner.background().clone())
    }
    pub fn catalog(&self) -> &SessionCatalog {
        &self.catalog
    }
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }
    pub fn agent(&self) -> &Arc<Agent> {
        &self.runtime.agent
    }
    pub fn resources(&self) -> &Resources {
        &self.resources
    }
    pub fn commands(&self) -> &CommandCatalog {
        &self.commands
    }
    pub fn instructions(&self) -> &str {
        self.resources.instructions()
    }
    pub fn session_id(&self) -> String {
        self.session.id().to_string()
    }
    /// Control this Session without shutting down a shared application.
    pub fn into_control<M: Serialize + Send + 'static>(self) -> SessionControl<M> {
        SessionControl::from_setup(self, false)
    }

    /// Control this Session as the application's sole lifecycle owner. Shutdown
    /// also closes admission and joins application-owned children and processes.
    /// Use `into_control` if other clients share those resources.
    pub fn into_application_control<M: Serialize + Send + 'static>(self) -> SessionControl<M> {
        SessionControl::from_setup(self, true)
    }
}

pub(crate) fn validate_model(
    runtime: &ApplicationRuntime,
    requested: Option<&ModelRef>,
) -> Result<()> {
    ensure!(
        requested.is_none_or(|model| model == runtime.agent.model()),
        "application returned a different model than requested"
    );
    Ok(())
}

fn check_switch_identity(expected: Option<uuid::Uuid>, session: &Session) -> Result<()> {
    ensure!(
        expected.is_none_or(|id| id == session.id()),
        "saved Session changed since it was selected; reopen the picker"
    );
    Ok(())
}

fn validate_workspace_owner(current: &dyn Application, next: &dyn Application) -> Result<()> {
    let same = match (current.owner(), next.owner()) {
        (None, None) => true,
        (Some(current), Some(next)) => Arc::ptr_eq(&current, &next),
        _ => false,
    };
    ensure!(same, "workspace recipe changed the application owner");
    Ok(())
}

fn check_stop(stop: &CancellationToken) -> Result<()> {
    ensure!(!stop.is_cancelled(), "binding preparation stopped");
    Ok(())
}

impl BindingSource {
    fn prepare(&self, cwd: Option<&Path>, model: Option<&ModelRef>) -> Result<PreparedBinding> {
        self.prepare_with(self.application.as_ref(), cwd, model)
    }

    fn prepare_with(
        &self,
        application: &dyn Application,
        cwd: Option<&Path>,
        model: Option<&ModelRef>,
    ) -> Result<PreparedBinding> {
        let resources = application.resources(cwd)?;
        let commands = application.commands(cwd)?;
        let runtime = match model {
            Some(model) => application.restore_runtime(cwd, model, self.questions.clone())?,
            None => application.runtime(cwd, None, self.questions.clone())?,
        };
        validate_model(&runtime, model)?;
        Ok(PreparedBinding {
            resources,
            commands,
            runtime,
        })
    }

    fn prepare_new(&self) -> Result<(PreparedBinding, Option<ModelRef>)> {
        use crate::{ModelBilling, model_setup::RouteNotConfigured};

        let cwd = self.session.cwd();
        let billing = self.runtime.billing.as_deref();
        let (runtime, unavailable_default) = if matches!(
            billing,
            Some(ModelBilling::ChatGptPlan(_))
        ) {
            // Do not implicitly leave an active plan or switch its account.
            (self.runtime.clone(), None)
        } else {
            let default = self.application.runtime(cwd, None, self.questions.clone());
            match default {
                Err(error)
                    if matches!(
                        billing,
                        Some(
                            ModelBilling::ApiKey
                                | ModelBilling::CustomApiKey
                                | ModelBilling::CustomEndpoint
                        )
                    ) && error.is::<RouteNotConfigured>() =>
                {
                    // A deleted configured default should not strand /new when
                    // the user has another selected route. Never scan other
                    // credentials or substitute a different billing authority.
                    let model = self.runtime.agent.model();
                    let runtime =
                        self.application
                            .runtime(cwd, Some(model), self.questions.clone())?;
                    validate_model(&runtime, Some(model))?;
                    ensure!(
                        runtime.billing.as_deref() == billing,
                        "current model billing changed; select the model explicitly before starting a new Session"
                    );
                    let missing = error.downcast::<RouteNotConfigured>()?.0;
                    (runtime, Some(missing))
                }
                result => (result?, None),
            }
        };
        Ok((
            PreparedBinding {
                resources: self.application.resources(cwd)?,
                commands: self.application.commands(cwd)?,
                runtime,
            },
            unavailable_default,
        ))
    }

    fn reload(&self, stop: &CancellationToken, result: BindingResult) -> Result<BindingDelta> {
        let resources = self.application.resources(self.session.cwd())?;
        let commands = self.application.commands(self.session.cwd())?;
        check_stop(stop)?;
        Ok(BindingDelta {
            prepared: PreparedChange::Resources(resources, commands),
            result,
        })
    }

    fn launch(self, change: BindingChange, work: &mut Preparation<BindingDelta>) {
        match change {
            BindingChange::SelectModel(model) => {
                work.launch(move |stop| self.select_model(model, None, stop))
            }
            BindingChange::SelectPlanModel(plan) => work
                .launch(move |stop| self.select_model(plan.identity().clone(), Some(plan), stop)),
            BindingChange::SwitchSession { .. } => work.launch(move |stop| async move {
                if let Some(owner) = self.application.owner() {
                    owner.reap_mcp().await?;
                }
                Preparation::start_blocking(stop.child_token(), move |stop| self.run(change, stop))
                    .join()
                    .await
            }),
            _ => work.launch_blocking(move |stop| self.run(change, stop)),
        }
    }

    async fn select_model(
        self,
        model: ModelRef,
        plan: Option<crate::ChatGptModel>,
        stop: CancellationToken,
    ) -> Result<BindingDelta> {
        let (session, runtime, commands, preferred) =
            Preparation::start_blocking(stop.child_token(), move |stop| {
                check_stop(&stop)?;
                self.session.ensure_idle()?;
                let commands = self.application.commands(self.session.cwd())?;
                let cwd = self.session.cwd();
                let runtime = match plan {
                    Some(plan) => self.application.plan_runtime(cwd, plan, self.questions)?,
                    None => self
                        .application
                        .runtime(cwd, Some(&model), self.questions)?,
                };
                validate_model(&runtime, Some(&model))?;
                let preferred = self.application.default_reasoning()?;
                Ok((self.session, runtime, commands, preferred))
            })
            .join()
            .await?;
        // No blocking worker or idle lease is held while credentials resolve.
        runtime.agent.preflight_access(&stop).await?;
        Preparation::start_blocking(stop.child_token(), move |stop| {
            check_stop(&stop)?;
            // Core rechecks idle and commits the model and effective effort together.
            let adjusted_reasoning = runtime.agent.switch_model(&session, preferred)?;
            Ok(BindingDelta {
                prepared: PreparedChange::Runtime(runtime, commands),
                result: BindingResult::ModelSelected { adjusted_reasoning },
            })
        })
        .join()
        .await
    }

    // Native leases, Store access and user callbacks stay on blocking workers.
    fn run(self, change: BindingChange, stop: CancellationToken) -> Result<BindingDelta> {
        check_stop(&stop)?;
        let delta: Result<_> = match change {
            BindingChange::ReloadResources => self.reload(&stop, BindingResult::ResourcesReloaded),
            BindingChange::SelectModel(_) | BindingChange::SelectPlanModel(_) => {
                unreachable!("model selection has an async preflight")
            }
            BindingChange::SelectReasoning(reasoning) => {
                check_stop(&stop)?;
                self.runtime
                    .agent
                    .select_reasoning(&self.session, reasoning)?;
                Ok(BindingDelta {
                    prepared: PreparedChange::Preference,
                    result: BindingResult::ReasoningSelected { reasoning },
                })
            }
            BindingChange::SetName(name) => {
                let name = self.session.set_name(name.as_deref())?;
                Ok(BindingDelta {
                    prepared: PreparedChange::Preference,
                    result: BindingResult::SessionNamed { name },
                })
            }
            BindingChange::NewSession => {
                let _idle = self.session.reserve_idle()?;
                // New Sessions use the default effort, unlike conversation copies.
                let (prepared, unavailable_default) = self.prepare_new()?;
                let reasoning = prepared
                    .runtime
                    .agent
                    .fit_reasoning(self.application.default_reasoning()?.unwrap_or_default())?;
                check_stop(&stop)?;
                let target = if self.session.is_persisted() {
                    SessionTarget::Create(self.catalog.new_path()?)
                } else {
                    SessionTarget::InMemory
                };
                let mut selection = prepared.runtime.agent.tool_selection().clone();
                if let Some(saved) = self.session.tool_selection() {
                    selection = selection.narrowed_by(saved);
                }
                let session = Arc::new(target.create_bound(
                    self.session.cwd(),
                    selection,
                    prepared.runtime.agent.model().clone(),
                    reasoning,
                )?);
                Ok(BindingDelta {
                    prepared: PreparedChange::Replacement(session, prepared),
                    result: BindingResult::SessionCreated {
                        unavailable_default,
                    },
                })
            }
            BindingChange::CloneSession => {
                let _idle = self.session.reserve_idle()?;
                // Keep the resolved runtime, including an unsaved route. A store
                // lookup could otherwise redirect or invalidate a valid copy.
                let prepared = PreparedBinding {
                    resources: self.application.resources(self.session.cwd())?,
                    commands: self.application.commands(self.session.cwd())?,
                    runtime: self.runtime.clone(),
                };
                check_stop(&stop)?;
                let session = Arc::new(if self.session.is_persisted() {
                    self.session.clone_to(self.catalog.new_path()?)?
                } else {
                    self.session.copy_in_memory(None)?
                });
                let session_id = session.id().to_string();
                Ok(BindingDelta {
                    prepared: PreparedChange::Replacement(session, prepared),
                    result: BindingResult::SessionCloned { session_id },
                })
            }
            BindingChange::ForkSession(point) => {
                let _idle = self.session.reserve_idle()?;
                let (model, _) = self.session.fork_preferences(point)?;
                let prepared = self.prepare(self.session.cwd(), Some(&model))?;
                check_stop(&stop)?;
                let session = Arc::new(if self.session.is_persisted() {
                    self.session.fork_to(self.catalog.new_path()?, point)?
                } else {
                    self.session.copy_in_memory(Some(point))?
                });
                let session_id = session.id().to_string();
                Ok(BindingDelta {
                    prepared: PreparedChange::Replacement(session, prepared),
                    result: BindingResult::SessionForked { session_id },
                })
            }
            BindingChange::NavigateContext {
                expected,
                head_entry,
            } => {
                let mut navigation = self.session.prepare_navigation(expected, head_entry)?;
                let prepared = self.prepare(self.session.cwd(), navigation.model())?;
                check_stop(&stop)?;
                let position = navigation.commit()?;
                Ok(BindingDelta {
                    prepared: PreparedChange::Replacement(self.session.clone(), prepared),
                    result: BindingResult::ContextNavigated(position),
                })
            }
            BindingChange::SwitchSession { path, expected_id } => {
                ensure!(
                    self.session.is_persisted(),
                    "cannot reopen a saved Session in a nonpersistent invocation"
                );
                self.session.ensure_idle()?;
                let (path, expected_id) = if expected_id.is_some() {
                    (path, expected_id)
                } else {
                    self.catalog.resolve_launch(path, &stop)?
                };
                let path = fs::canonicalize(path)?;
                if self
                    .session
                    .file_path()
                    .is_ok_and(|current| current == path)
                {
                    check_switch_identity(expected_id, &self.session)?;
                    // A checked picker row describes the file, not just the
                    // current in-memory binding at that path.
                    if let Some(id) = expected_id {
                        ensure!(
                            Session::inspect_id(&path)? == id,
                            "saved Session changed since it was selected; reopen the picker"
                        );
                    }
                    return self.reload(
                        &stop,
                        BindingResult::SessionSwitched {
                            diagnostics: Vec::new(),
                        },
                    );
                }
                let ion_core::SessionLocation { id, cwd, .. } = Session::inspect_location(&path)?;
                ensure!(
                    expected_id.is_none_or(|expected| id == expected),
                    "saved Session changed since it was selected; reopen the picker"
                );
                let changes_workspace = cwd.as_deref() != self.session.cwd();
                let destination = if changes_workspace {
                    let cwd = cwd
                        .as_deref()
                        .context("cannot resume a workspace-free Session in coding chat")?;
                    let workspace = crate::workspace_identity::WorkspaceIdentity::capture(cwd)?;
                    ensure!(
                        workspace.path() == cwd,
                        "saved working directory no longer identifies the same workspace"
                    );
                    Some(workspace)
                } else {
                    None
                };
                check_stop(&stop)?;
                let session = match self
                    .background
                    .as_ref()
                    .and_then(|owner| owner.parent(&path))
                {
                    Some(parent) => parent,
                    None => Arc::new(Session::open(path)?),
                };
                check_switch_identity(Some(id), &session)?;
                ensure!(
                    session.cwd() == cwd.as_deref(),
                    "saved Session working directory changed during preparation"
                );
                let model = {
                    let _idle = session.reserve_idle()?;
                    session.model_preference()?
                };
                let (prepared, workspace, diagnostics) = if let Some(workspace) = destination {
                    ensure!(
                        model.is_some(),
                        "saved Session has no model; reopen it explicitly with a model before switching"
                    );
                    let recipe = self
                        .application
                        .workspace_recipe(workspace.path(), stop.child_token())?;
                    validate_workspace_owner(
                        self.application.as_ref(),
                        recipe.application.as_ref(),
                    )?;
                    let prepared = self.prepare_with(
                        recipe.application.as_ref(),
                        Some(workspace.path()),
                        model.as_ref(),
                    )?;
                    workspace.check()?;
                    (
                        prepared,
                        Some((
                            recipe.application,
                            self.catalog.in_workspace(Some(workspace.path().to_owned())),
                        )),
                        recipe.diagnostics,
                    )
                } else {
                    (
                        self.prepare(session.cwd(), model.as_ref())?,
                        None,
                        Vec::new(),
                    )
                };
                check_stop(&stop)?;
                Ok(BindingDelta {
                    prepared: PreparedChange::Switch(Box::new(PreparedSwitch {
                        session,
                        expected_model: model,
                        prepared,
                        workspace,
                    })),
                    result: BindingResult::SessionSwitched { diagnostics },
                })
            }
        };
        let delta = delta?;
        match &delta.prepared {
            PreparedChange::Replacement(session, _) => self.retirements.register(session)?,
            PreparedChange::Switch(switch) => self.retirements.register(&switch.session)?,
            _ => {}
        }
        Ok(delta)
    }
}

impl<M: Serialize + Send + 'static> SessionControl<M> {
    pub fn retirements(&self) -> crate::SessionRetirements {
        self.setup.retirements()
    }

    pub fn owner(&self) -> Option<Arc<crate::ApplicationOwner>> {
        self.setup.owner()
    }
    pub fn background(&self) -> Option<Arc<crate::BackgroundOwner>> {
        self.setup.background()
    }
    pub fn catalog(&self) -> &SessionCatalog {
        self.setup.catalog()
    }
    pub fn session(&self) -> &Arc<Session> {
        self.setup.session()
    }
    pub fn agent(&self) -> &Arc<Agent> {
        self.setup.agent()
    }
    pub fn provider_usage(&self) -> Option<&Arc<crate::ProviderUsage>> {
        self.setup.runtime.provider_usage.as_ref()
    }

    pub fn model_billing(&self) -> Option<&crate::ModelBilling> {
        self.setup.runtime.billing.as_deref()
    }
    pub fn resources(&self) -> &Resources {
        self.setup.resources()
    }
    pub fn commands(&self) -> &CommandCatalog {
        self.setup.commands()
    }
    pub fn instructions(&self) -> &str {
        self.setup.instructions()
    }
    pub fn session_id(&self) -> String {
        self.setup.session_id()
    }

    /// Reserve the one binding/result slot before any worker or write starts.
    /// No metadata is retained here; RPC keeps its one bounded command credit
    /// until BindingFinished is transferred. Reload alone may overlap live work.
    pub fn start_binding(&mut self, change: BindingChange) -> Result<BindingOperationId> {
        ensure!(
            self.binding.is_none(),
            "join or take the previous binding result first"
        );
        self.ensure_binding_start(matches!(&change, BindingChange::ReloadResources))?;
        tokio::runtime::Handle::try_current()
            .context("binding preparation requires a Tokio runtime")?;
        let source = BindingSource {
            application: self.setup.application.clone(),
            catalog: self.setup.catalog.clone(),
            session: self.setup.session.clone(),
            runtime: self.setup.runtime.clone(),
            questions: self.setup.questions.clone(),
            background: self.background(),
            retirements: self.setup.retirements.clone(),
        };
        let operation = BindingOperationId(uuid::Uuid::now_v7());
        let stop = source
            .background
            .as_ref()
            .map_or_else(CancellationToken::new, |owner| owner.work_stop());
        self.reserve_binding_result()?;
        // Reopening an already-released Session must wait for its physical
        // writer close, not fail spuriously or block a native worker behind
        // another task on the same bounded pool. Live external leases are not
        // awaited and remain ordinary AlreadyOpen refusals.
        let retirements = if matches!(change, BindingChange::SwitchSession { .. }) {
            self.setup.retirements.released()
        } else {
            Vec::new()
        };
        self.binding = Some(BindingWork::Running {
            operation,
            work: Preparation::pending(stop),
            launch: Some(BindingLaunch {
                source,
                change,
                retirements,
            }),
        });
        if let Some(BindingWork::Running { work, launch, .. }) = self.binding.as_mut()
            && launch
                .as_ref()
                .is_some_and(|pending| pending.retirements.is_empty())
        {
            let BindingLaunch { source, change, .. } = launch.take().expect("pending launch");
            source.launch(change, work);
        }
        Ok(operation)
    }

    /// Borrow the retained worker. Abandoning this wait leaves both the worker
    /// and its eventual committed delta in the Controller's one binding slot.
    pub async fn join_binding(&mut self, operation: BindingOperationId) -> Result<BindingFinished> {
        let binding = self
            .binding
            .as_mut()
            .context("no retained binding operation")?;
        ensure!(
            binding.operation() == operation,
            "binding operation identity differs"
        );
        if binding.is_running() {
            let result = binding.join().await;
            // No await between consuming the worker and retaining its outcome.
            self.finish_binding(result);
        }
        Ok(self
            .take_binding_result()
            .expect("joined binding outcome retained"))
    }

    /// Transfer a finished result once. Running work is never removed here.
    pub fn take_binding_result(&mut self) -> Option<BindingFinished> {
        if !matches!(self.binding, Some(BindingWork::Finished(_))) {
            return None;
        }
        self.release_binding_result();
        match self.binding.take().expect("finished binding") {
            BindingWork::Finished(finished) => Some(finished),
            BindingWork::Running { .. } => unreachable!("finished binding checked"),
        }
    }

    /// Controller drive calls this immediately after BindingWork::join, even
    /// when stopped or closed. A successful Core commit cannot be rolled back
    /// by suppressing Host adoption; readers may sample a causal earlier cut.
    pub(crate) fn finish_binding(&mut self, result: Result<BindingDelta>) {
        let binding = self.binding.as_ref().expect("retained binding worker");
        let operation = binding.operation();
        let stop_requested = binding.is_stopped();
        let result = result.and_then(|delta| {
            if matches!(&delta.result, BindingResult::SessionSwitched { .. }) {
                ensure!(!stop_requested, "binding preparation stopped");
            }
            match delta.prepared {
                PreparedChange::Resources(resources, commands) => {
                    self.completions.invalidate_binding();
                    self.setup.resources = resources;
                    self.setup.commands = commands;
                }
                PreparedChange::Runtime(runtime, commands) => {
                    self.completions.invalidate_binding();
                    self.setup.runtime = runtime;
                    self.setup.commands = commands;
                }
                PreparedChange::Preference => {
                    if matches!(delta.result, BindingResult::ReasoningSelected { .. }) {
                        self.completions.invalidate_binding();
                    }
                }
                PreparedChange::Replacement(session, prepared) => self.publish(session, prepared),
                PreparedChange::Switch(switch) => {
                    let PreparedSwitch {
                        session,
                        expected_model,
                        prepared,
                        workspace,
                    } = *switch;
                    let old = self.setup.session.clone();
                    let target = session.clone();
                    let _old = old.reserve_idle()?;
                    let _new = target.reserve_idle_at_model(expected_model.as_ref())?;
                    if let Some((application, catalog)) = workspace {
                        self.setup.application = application;
                        self.setup.catalog = catalog;
                    }
                    self.publish(session, prepared);
                }
            }
            Ok(delta.result)
        });
        self.binding = Some(BindingWork::Finished(BindingFinished {
            operation,
            result,
            stop_requested,
        }));
    }

    async fn change_binding(&mut self, change: BindingChange) -> Result<BindingResult> {
        let operation = self.start_binding(change)?;
        self.join_binding(operation).await?.result
    }

    /// Active/queued inputs retain their admitted instruction snapshots.
    pub async fn reload_resources(&mut self) -> Result<()> {
        self.change_binding(BindingChange::ReloadResources).await?;
        Ok(())
    }
    pub async fn select_model(&mut self, model: ModelRef) -> Result<()> {
        self.change_binding(BindingChange::SelectModel(model))
            .await?;
        Ok(())
    }
    pub async fn select_reasoning(&mut self, reasoning: Reasoning) -> Result<()> {
        self.change_binding(BindingChange::SelectReasoning(reasoning))
            .await?;
        Ok(())
    }
    pub async fn set_name(&mut self, name: Option<String>) -> Result<()> {
        self.change_binding(BindingChange::SetName(name)).await?;
        Ok(())
    }
    pub async fn new_session(&mut self) -> Result<()> {
        self.change_binding(BindingChange::NewSession).await?;
        Ok(())
    }
    pub async fn clone_session(&mut self) -> Result<String> {
        match self.change_binding(BindingChange::CloneSession).await? {
            BindingResult::SessionCloned { session_id } => Ok(session_id),
            _ => unreachable!("clone worker returns its Session identity"),
        }
    }
    pub async fn fork_session(&mut self, point: ForkPoint) -> Result<String> {
        match self
            .change_binding(BindingChange::ForkSession(point))
            .await?
        {
            BindingResult::SessionForked { session_id } => Ok(session_id),
            _ => unreachable!("fork worker returns its Session identity"),
        }
    }
    pub async fn navigate_context(
        &mut self,
        expected: ContextPosition,
        head_entry: u64,
    ) -> Result<ContextPosition> {
        match self
            .change_binding(BindingChange::NavigateContext {
                expected,
                head_entry,
            })
            .await?
        {
            BindingResult::ContextNavigated(position) => Ok(position),
            _ => unreachable!("navigation worker returns the committed position"),
        }
    }
    pub async fn switch_session(&mut self, path: PathBuf) -> Result<()> {
        self.change_binding(BindingChange::SwitchSession {
            path,
            expected_id: None,
        })
        .await?;
        Ok(())
    }

    fn publish(&mut self, session: Arc<Session>, prepared: PreparedBinding) {
        if let Some(questions) = &self.setup.questions {
            questions.rebind_session(self.owner, session.id());
        }
        self.completions.rebind(session.id());
        self.setup.session = session;
        self.setup.runtime = prepared.runtime;
        self.setup.resources = prepared.resources;
        self.setup.commands = prepared.commands;
    }
}

#[cfg(test)]
#[path = "binding_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "binding_io_tests.rs"]
mod io_tests;
