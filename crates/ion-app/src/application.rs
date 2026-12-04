//! Application-owned assembly. Shared control never adds capabilities here.
use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
use ion_ai::{BoxFuture, ModelRef, Reasoning};
use ion_core::{Agent, AgentLimits, Session, ToolSelection, ToolSource, UserShellObservation};
use tokio_util::sync::CancellationToken;

use crate::{
    ChatGptModel, CommandCatalog, Host, LocalTools, QuestionCustody, Resources, Selection,
    SessionOptions, SessionSetup, SessionTarget,
};

mod owner;
mod subagent;
mod unavailable_model;

pub use owner::ApplicationOwner;

/// Retained recipe used for initial assembly, reload and idle replacement.
/// Implementations select the complete model/tool environment, not additions to
/// coding defaults. A missing model requests the application's own default.
pub trait Application: Send + Sync {
    /// Shared native-resource custody for this application's Sessions, including
    /// managed children. Custom recipes may use the scope exposed by SessionSetup.
    fn session_retirements(&self) -> Option<crate::SessionRetirements> {
        None
    }
    fn resources(&self, cwd: Option<&Path>) -> Result<Resources>;
    /// Explicit user-command metadata. Custom applications inherit no
    /// executable catalog; this is separate from model tools and instructions.
    fn commands(&self, _cwd: Option<&Path>) -> Result<CommandCatalog> {
        Ok(CommandCatalog::default())
    }
    /// Explicit user MCP management authority, separate from model tool access.
    /// Restricted recipes and managed children inherit none.
    fn mcp_tools(&self) -> Option<Arc<crate::McpTools>> {
        None
    }
    /// Prepare a replacement recipe for a different workspace without
    /// starting tools or contacting the model. The application owner stays put.
    fn workspace_recipe(&self, _cwd: &Path, _stop: CancellationToken) -> Result<WorkspaceRecipe> {
        anyhow::bail!("this application does not support switching workspaces")
    }
    fn runtime(
        &self,
        cwd: Option<&Path>,
        model: Option<&ModelRef>,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime>;
    /// Optional operator preference for fresh Sessions and explicit model switches.
    /// Passive resume never consults it.
    fn default_reasoning(&self) -> Result<Option<Reasoning>> {
        Ok(None)
    }
    /// Bind an existing Session's saved identity without requiring model access.
    /// A recipe may return an inert route for history browsing, but must
    /// preserve the identity and refuse generation if that route is unavailable.
    fn restore_runtime(
        &self,
        cwd: Option<&Path>,
        model: &ModelRef,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        self.runtime(cwd, Some(model), questions)
    }
    /// Assemble a route explicitly selected from a ChatGPT account's model list.
    fn plan_runtime(
        &self,
        _cwd: Option<&Path>,
        _model: ChatGptModel,
        _questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        anyhow::bail!("this application does not support selecting ChatGPT plan models")
    }
    /// Stable application-lifetime custody, independent of any Session's
    /// shutdown or binding. Return the same retained owner on every call;
    /// the outer application explicitly closes/joins it before its environment.
    fn owner(&self) -> Option<Arc<ApplicationOwner>> {
        None
    }
}

/// Passive preparation of an application recipe for one saved workspace.
pub struct WorkspaceRecipe {
    pub application: Arc<dyn Application>,
    pub diagnostics: Vec<String>,
}

/// Explicit authority for direct user shell commands, separate from model tools.
pub trait UserShell: Send + Sync {
    /// Preflight before durable admission/recovery. The returned callback is
    /// cold, owns its execution route and receives Core's retained stop token.
    fn prepare(&self, command: &str) -> Result<PreparedShell>;
}

/// A nonblocking, provisional observation of bytes read from a direct shell.
pub type ShellOutputObserver = Arc<dyn Fn(ion_core::OutputStream, &[u8]) + Send + Sync>;

/// The model limits are present only for commands shared with model context.
/// An executor can keep its result opaque or supply a bounded model view.
pub type PreparedShell = Box<
    dyn FnOnce(
            CancellationToken,
            ion_core::ArtifactSink,
            Option<ShellOutputObserver>,
            Option<AgentLimits>,
        ) -> BoxFuture<'static, UserShellObservation>
        + Send,
>;

#[derive(Clone)]
pub struct ApplicationRuntime {
    pub agent: Arc<Agent>,
    pub shell: Option<Arc<dyn UserShell>>,
    /// Allow explicit client attachments to read local files. This is not an OS
    /// sandbox or a path allowlist. In-memory content needs no file authority.
    pub allow_file_attachments: bool,
    /// Process supervision captured by this runtime, not a tool grant. Managed
    /// delegation joins/releases this child's scope before returning its result.
    pub processes: Option<Arc<crate::ProcessOwner>>,
    pub provider_usage: Option<Arc<crate::ProviderUsage>>,
    pub billing: Option<Arc<ModelBilling>>,
}

impl ApplicationRuntime {
    /// No native input or shell authority is inherited by a custom application.
    pub fn new(agent: Arc<Agent>) -> Self {
        Self {
            agent,
            shell: None,
            allow_file_attachments: false,
            processes: None,
            provider_usage: None,
            billing: None,
        }
    }
}

/// The selected route's billing authority, without credential material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelBilling {
    ApiKey,
    CustomApiKey,
    CustomEndpoint,
    Unavailable,
    ChatGptPlan(Option<crate::auth::chatgpt::ProfileId>),
}

#[derive(Clone)]
enum SelectionPolicy {
    Explicit(ToolSelection),
    ReadOnly,
}

#[derive(Clone)]
enum CodingRole {
    Main(Arc<ApplicationOwner>),
    Subagent,
}

/// A coding model binding; plan authority is never representable as a
/// configured HTTP endpoint or API-key credential.
#[derive(Clone)]
pub enum CodingModel {
    Configured(Selection),
    ChatGpt(ChatGptModel),
    /// A saved identity with no current configured route. It cannot generate.
    Unavailable(ModelRef),
}

impl From<Selection> for CodingModel {
    fn from(value: Selection) -> Self {
        Self::Configured(value)
    }
}

impl CodingModel {
    pub fn identity(&self) -> ModelRef {
        match self {
            Self::Configured(model) => model.identity(),
            Self::ChatGpt(model) => model.identity().clone(),
            Self::Unavailable(model) => model.clone(),
        }
    }

    pub fn image_input(&self) -> bool {
        matches!(self, Self::Configured(model) if model.image_input)
    }
}

/// The local coding application: native tools, managed delegation, discovered
/// resources and optional additional tools. Shared control owns none of these defaults.
#[derive(Clone)]
pub struct CodingApplication {
    host: Arc<Host>,
    // Reuse already-resolved launch authority only for this exact identity.
    chatgpt: Option<ChatGptModel>,
    gateway_transport: Option<Arc<crate::gateway::ScopedGatewayTransport>>,
    external_tools: Option<Arc<dyn ToolSource>>,
    mcp: CodingMcp,
    persistent_session: bool,
    code_mode: bool,
    selection: SelectionPolicy,
    role: CodingRole,
    processes: Arc<crate::ProcessOwner>,
    command_environment: Option<Arc<crate::CommandEnvironment>>,
    search_settings: Option<Arc<crate::SearchSettings>>,
    tool_veto: Option<Arc<crate::ToolVetoSettings>>,
    session_retirements: crate::SessionRetirements,
}

#[derive(Clone)]
enum CodingMcp {
    Disabled,
    Fixed(Arc<crate::McpTools>),
    Workspace(Option<Arc<owner::WorkspaceMcp>>),
}

impl CodingMcp {
    fn manager(&self) -> Option<&Arc<crate::McpTools>> {
        match self {
            Self::Disabled => None,
            Self::Fixed(tools) => Some(tools),
            Self::Workspace(tools) => tools.as_ref().map(|scope| scope.tools()),
        }
    }

    fn tool_source(&self) -> Option<Arc<dyn ToolSource>> {
        match self {
            Self::Disabled | Self::Workspace(None) => None,
            Self::Fixed(tools) => Some(tools.clone()),
            Self::Workspace(Some(scope)) => Some(scope.clone()),
        }
    }
}

/// Apply the coding preset only to its own static registrations, not to
/// configured MCP or embedder tools (even if they use a built-in name).
struct CodingBuiltins(Vec<Arc<dyn ToolSource>>);

impl ToolSource for CodingBuiltins {
    fn registrations(self: Arc<Self>) -> Vec<ion_core::ToolRegistration> {
        self.0
            .iter()
            .flat_map(|source| source.clone().registrations())
            .map(|mut registration| {
                let definition = &mut registration.definition;
                if !matches!(
                    definition.spec.name.as_str(),
                    "read" | "bash" | "edit" | "write"
                ) {
                    definition.exposure = ion_core::ToolExposure::Optional;
                }
                registration
            })
            .collect()
    }
}

const READ_ONLY_TOOLS: &[&str] = &[
    "read",
    "ls",
    "find",
    "grep",
    "web_fetch",
    "web_search",
    "history",
    "list_mcp_resources",
    "list_mcp_resource_templates",
    "read_mcp_resource",
    "code_mode",
];

impl CodingApplication {
    pub fn new(host: Arc<Host>, external_tools: Option<Arc<dyn ToolSource>>) -> Self {
        let processes = Arc::new(crate::ProcessOwner::new(64).expect("supported process capacity"));
        let owner = Arc::new(ApplicationOwner::new(
            Arc::new(crate::BackgroundOwner::new(64).expect("supported custody capacity")),
            processes.clone(),
        ));
        Self {
            host,
            chatgpt: None,
            gateway_transport: None,
            external_tools,
            mcp: CodingMcp::Disabled,
            persistent_session: true,
            code_mode: false,
            selection: SelectionPolicy::Explicit(ToolSelection::all()),
            role: CodingRole::Main(owner),
            processes,
            command_environment: None,
            search_settings: None,
            tool_veto: None,
            session_retirements: crate::SessionRetirements::default(),
        }
    }

    /// Send matching custom model requests through a trusted embedder instead
    /// of native HTTP. The grant covers one exact route and physical workspace;
    /// it is not persisted, inherited by children, or carried across workspaces.
    /// An altered route with the same identity requires explicit rebinding.
    pub fn with_gateway_transport(
        mut self,
        cwd: &Path,
        selected: &Selection,
        transport: Arc<dyn crate::GatewayTransport>,
    ) -> Result<Self> {
        anyhow::ensure!(
            self.gateway_transport.is_none(),
            "this coding application already has a gateway transport binding"
        );
        selected.validate_route_authority()?;
        anyhow::ensure!(
            selected.is_custom(),
            "gateway transport requires a custom model route"
        );
        crate::HttpModelService::validate_endpoint(&selected.endpoint)?;
        let workspace = crate::workspace_identity::WorkspaceIdentity::capture(cwd)?;
        self.gateway_transport = Some(Arc::new(crate::gateway::ScopedGatewayTransport {
            selected: selected.clone(),
            workspace,
            transport,
        }));
        Ok(self)
    }

    /// Install shared MCP access and explicit user management authority.
    /// Managed children share access, not this management grant.
    pub fn with_mcp_tools(mut self, tools: Arc<crate::McpTools>) -> Self {
        self.mcp = CodingMcp::Fixed(tools);
        self
    }

    /// Capture the Host's trusted MCP definitions for the workspace. With
    /// `start_connections` false this is entirely passive. Definitions follow
    /// future workspace replacements; lifetime belongs to the application.
    pub fn configure_workspace_mcp(
        &mut self,
        cwd: &Path,
        stop: CancellationToken,
        retention: crate::McpDiagnostics,
        start_connections: bool,
    ) -> Result<Vec<String>> {
        let owner = self
            .owner()
            .context("workspace MCP requires application ownership")?;
        anyhow::ensure!(!stop.is_cancelled(), "workspace MCP preparation stopped");
        let workspace = crate::workspace_identity::WorkspaceIdentity::capture(cwd)?;
        let startup = self.host.prepare_external_tools(
            workspace.path(),
            owner.background().work_stop(),
            retention,
        );
        workspace.check()?;
        anyhow::ensure!(!stop.is_cancelled(), "workspace MCP preparation stopped");
        let scope = startup
            .tools
            .map(|tools| {
                tools.validate_workspace(&workspace)?;
                owner.own_mcp(tools)
            })
            .transpose()?;
        let startup = crate::McpStartup {
            tools: scope.as_ref().map(|scope| scope.tools().clone()),
            diagnostics: startup.diagnostics,
        };
        self.mcp = CodingMcp::Workspace(scope);
        if start_connections {
            startup.start_connections();
        }
        Ok(startup.diagnostics)
    }

    /// Supply the complete command environment for a service/library binding.
    /// This skips the user settings file and ambient command-environment
    /// discovery. Search uses built-in routing unless `with_search_settings`
    /// supplies explicit policy; native search still uses the selected profile.
    pub fn with_command_environment(mut self, environment: Arc<crate::CommandEnvironment>) -> Self {
        self.command_environment = Some(environment);
        self
    }

    /// Supply complete search routing policy rather than reading user settings.
    pub fn with_search_settings(mut self, settings: Arc<crate::SearchSettings>) -> Self {
        self.search_settings = Some(settings);
        self
    }

    /// Supply an operator program veto, captured across child recipes. Explicit
    /// command environments otherwise skip ambient user settings, including vetoes.
    pub fn with_tool_veto(mut self, settings: Arc<crate::ToolVetoSettings>) -> Self {
        self.tool_veto = Some(settings);
        self
    }

    /// Enable composition for this application, including later replacements.
    pub fn with_code_mode(mut self, enabled: bool) -> Self {
        self.code_mode = enabled;
        self
    }

    /// Narrow model-visible tools without changing the application's authority.
    /// This is not an OS sandbox; excluded tools are not reachable by model calls
    /// or Code Mode, but user shell commands and host-side application actions
    /// remain separate.
    pub fn with_tool_selection(mut self, selection: ToolSelection) -> Self {
        self.selection = SelectionPolicy::Explicit(selection);
        self
    }

    /// Select the read-only coding tools. This narrows model-visible tools and
    /// excludes managed children; explicit user shell and user commands remain
    /// separate authority. It is a model-loadout policy, not an OS or credential
    /// boundary.
    pub fn with_read_only_tools(mut self) -> Self {
        self.selection = SelectionPolicy::ReadOnly;
        self
    }

    /// Resolve the workspace path, acquire the writer, and prepare the binding off-executor.
    /// An existing Session must belong to the same canonical workspace. Retain the handle
    /// through Stop and join: abandoning a borrowed wait does not discard native work or
    /// an already committed preference.
    pub fn open_session(
        &self,
        target: SessionTarget,
        cwd: std::path::PathBuf,
        selected: impl Into<CodingModel>,
        options: SessionOptions,
        resources: Resources,
        stop: tokio_util::sync::CancellationToken,
    ) -> crate::binding::SetupPreparation {
        let application = self.clone();
        let selected = selected.into();
        crate::binding::SetupPreparation::start(stop, move |stop| {
            let cwd = cwd
                .canonicalize()
                .with_context(|| format!("cannot resolve working directory {}", cwd.display()))?;
            anyhow::ensure!(cwd.is_dir(), "working directory is not a directory");
            let selection = application.tool_selection(options.questions.is_some());
            let questions = options.questions.map(Arc::new);
            let target = match target {
                SessionTarget::OpenOrCreate(path) => {
                    if path.try_exists()? {
                        SessionTarget::Open {
                            path,
                            expected_id: None,
                        }
                    } else {
                        SessionTarget::Create(path)
                    }
                }
                target => target,
            };
            let (application, runtime) = application.setup_runtime(
                &cwd,
                &selected,
                questions.clone(),
                target.is_persisted(),
            )?;
            if let Some(reasoning) = options.reasoning {
                runtime.agent.validate_reasoning(reasoning)?;
            }
            anyhow::ensure!(!stop.is_cancelled(), "binding preparation stopped");
            let (session, reasoning) = match target {
                target @ (SessionTarget::Create(_) | SessionTarget::InMemory) => {
                    let reasoning = match options.reasoning {
                        Some(explicit) => explicit,
                        None => runtime
                            .agent
                            .fit_reasoning(application.default_reasoning()?.unwrap_or_default())?,
                    };
                    anyhow::ensure!(!stop.is_cancelled(), "binding preparation stopped");
                    let session = target.create_bound(
                        Some(&cwd),
                        selection,
                        runtime.agent.model().clone(),
                        reasoning,
                    )?;
                    (Arc::new(session), None)
                }
                target => (target.acquire(Some(&cwd))?, options.reasoning),
            };
            anyhow::ensure!(!stop.is_cancelled(), "binding preparation stopped");
            SessionSetup::from_prepared(
                session,
                application.host.sessions(Some(cwd)),
                Arc::new(application),
                resources,
                runtime,
                reasoning,
                questions,
            )
        })
    }

    /// Restore a configured identity without credentials, never a default or
    /// a pattern match. Missing definitions leave an inert route for browsing.
    pub fn restore_configured_model(&self, model: &ModelRef) -> Result<CodingModel> {
        match self.host.models().resolve_identity(model) {
            Ok(selection) => Ok(selection.into()),
            Err(error) if error.is::<crate::model_setup::RouteNotConfigured>() => {
                Ok(CodingModel::Unavailable(model.clone()))
            }
            Err(error) => Err(error),
        }
    }

    /// Explicit blocking construction for offline factories and blocking workers.
    /// Preserve the executable's already-resolved initial route (including
    /// explicit overrides); subsequent selections use this application's store.
    /// Supply the resource snapshot from `Application::resources` so launch
    /// preflight and binding use the same discovered bytes.
    pub fn setup(
        &self,
        session: Arc<Session>,
        selected: impl Into<CodingModel>,
        reasoning: Option<ion_ai::Reasoning>,
        questions: Option<QuestionCustody>,
        resources: Resources,
    ) -> Result<SessionSetup> {
        let questions = questions.map(Arc::new);
        let cwd = session
            .cwd()
            .context("coding requires a working directory")?;
        let catalog = self.host.sessions(Some(cwd.to_path_buf()));
        let (recipe, runtime) = self.setup_runtime(
            cwd,
            &selected.into(),
            questions.clone(),
            session.is_persisted(),
        )?;
        SessionSetup::from_prepared(
            session,
            catalog,
            Arc::new(recipe),
            resources,
            runtime,
            reasoning,
            questions,
        )
    }

    fn setup_runtime(
        &self,
        cwd: &Path,
        selected: &CodingModel,
        questions: Option<Arc<QuestionCustody>>,
        persistent_session: bool,
    ) -> Result<(Self, ApplicationRuntime)> {
        let mut recipe = self.clone();
        recipe.persistent_session = persistent_session;
        anyhow::ensure!(
            persistent_session
                || recipe.mcp.manager().is_none_or(
                    |manager| manager.diagnostics_retention() == crate::McpDiagnostics::Memory
                ),
            "an in-memory Session requires memory-only MCP diagnostics"
        );
        recipe.chatgpt = match selected {
            CodingModel::ChatGpt(model) => Some(model.clone()),
            CodingModel::Configured(_) | CodingModel::Unavailable(_) => None,
        };
        let runtime = recipe.runtime_with_selection(cwd, selected, questions)?;
        Ok((recipe, runtime))
    }

    fn tool_selection(&self, ask_available: bool) -> ToolSelection {
        match &self.selection {
            SelectionPolicy::Explicit(selection) => selection.clone(),
            SelectionPolicy::ReadOnly => {
                let mut names = READ_ONLY_TOOLS
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<Vec<_>>();
                if ask_available {
                    names.push("ask_user_question".into());
                }
                ToolSelection::include(names)
            }
        }
    }

    fn runtime_with_selection(
        &self,
        cwd: &Path,
        selected: &CodingModel,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        let workspace = crate::workspace_identity::WorkspaceIdentity::capture(cwd)?;
        let transport = if let Some(scope) = &self.gateway_transport {
            anyhow::ensure!(
                workspace == scope.workspace,
                "gateway transport is scoped to its original workspace"
            );
            match selected {
                CodingModel::Configured(model) if model.identity() == scope.selected.identity() => {
                    anyhow::ensure!(
                        *model == scope.selected,
                        "custom gateway route changed; bind the transport again"
                    );
                    Some(scope.transport.clone())
                }
                _ => None,
            }
        } else {
            None
        };
        let cwd = workspace.path();
        let settings = if self.command_environment.is_none() {
            crate::user_settings::UserSettings::load(self.host.config_root())?
        } else {
            crate::user_settings::UserSettings::default()
        };
        let environment = match &self.command_environment {
            Some(environment) => environment.clone(),
            None => Arc::new(crate::CommandEnvironment::coding_with_settings(
                settings.shell()?,
            )?),
        };
        let search_settings = match &self.search_settings {
            Some(settings) => settings.clone(),
            None => Arc::new(settings.search()?),
        };
        let tool_veto = match &self.tool_veto {
            Some(settings) => Some(settings.clone()),
            None => settings.tool_veto()?.map(Arc::new),
        };
        let policy = tool_veto
            .as_ref()
            .map(|settings| {
                crate::ToolVeto::new(cwd, settings.clone(), environment.clone()).map(Arc::new)
            })
            .transpose()?;
        if let Some(tools) = self.mcp.manager() {
            tools.validate_workspace(&workspace)?;
        }
        let native = Arc::new(
            LocalTools::with_environment(cwd, environment.clone())?.with_project_instructions(),
        );
        anyhow::ensure!(
            native.workspace_path() == workspace.path(),
            "native tools resolved a different workspace"
        );
        workspace.check()?;
        let mut builtins: Vec<Arc<dyn ToolSource>> =
            vec![native.clone(), Arc::new(crate::WebTools::new()?)];
        if let CodingModel::Configured(selected) = selected {
            builtins.push(Arc::new(crate::SearchTools::coding(
                selected,
                self.host.credentials(),
                &search_settings,
            )?));
        }
        let mut processes = crate::ProcessTools::with_environment(
            cwd,
            self.processes.clone(),
            environment.clone(),
        )?;
        if let CodingRole::Main(owner) = &self.role {
            processes = processes.with_completions(owner.completions().clone());
        }
        builtins.push(Arc::new(processes));
        if self.persistent_session
            && let CodingRole::Main(owner) = &self.role
        {
            builtins.push(Arc::new(subagent::Subagent::new(
                self,
                cwd,
                selected,
                owner,
                environment.clone(),
                search_settings,
                tool_veto.clone(),
            )));
        }
        let ask_available = questions.is_some();
        if let Some(questions) = questions {
            builtins.push(Arc::new(crate::QuestionTools::new(questions)));
        }
        let mut sources: Vec<Arc<dyn ToolSource>> = vec![Arc::new(CodingBuiltins(builtins))];
        sources.extend(self.mcp.tool_source());
        sources.extend(self.external_tools.iter().cloned());
        let tools = ion_core::ToolSet::new(sources)
            .with_selection(self.tool_selection(ask_available))
            .with_history(ion_core::ToolExposure::Optional);
        let tools = if self.code_mode {
            tools.with_code_mode(
                Arc::new(crate::code_mode::QuickJs),
                ion_core::CodeLimits::default(),
            )
        } else {
            tools
        };
        let tools = if let Some(policy) = policy {
            tools.with_policy(policy)
        } else {
            tools
        };
        let tools = Arc::new(tools);
        let (agent, provider_usage, billing) = match selected {
            CodingModel::Configured(model) => {
                let (agent, billing) = self.host.agent_with_billing(model, tools, transport)?;
                let usage = crate::ProviderUsage::for_selection(model, self.host.credentials());
                (agent, usage, billing)
            }
            CodingModel::ChatGpt(model) => (
                model.agent_with_clock(tools, self.host.clock.clone()),
                None,
                ModelBilling::ChatGptPlan(model.profile().cloned()),
            ),
            CodingModel::Unavailable(model) => (
                Arc::new(Agent::with_tool_set_and_clock(
                    Arc::new(unavailable_model::UnavailableModel::new(model)),
                    tools,
                    model.clone(),
                    self.host.clock.clone(),
                )),
                None,
                ModelBilling::Unavailable,
            ),
        };
        Ok(ApplicationRuntime {
            agent,
            shell: Some(native),
            allow_file_attachments: true,
            processes: Some(self.processes.clone()),
            provider_usage,
            billing: Some(Arc::new(billing)),
        })
    }
}

impl Application for CodingApplication {
    fn workspace_recipe(&self, cwd: &Path, stop: CancellationToken) -> Result<WorkspaceRecipe> {
        anyhow::ensure!(
            self.gateway_transport.is_none(),
            "gateway transport is scoped to its original workspace; bind a separate coding application"
        );
        anyhow::ensure!(
            matches!(self.role, CodingRole::Main(_))
                && self.external_tools.is_none()
                && !matches!(self.mcp, CodingMcp::Fixed(_)),
            "this coding application's injected tools are scoped to the original workspace"
        );
        let mut recipe = self.clone();
        anyhow::ensure!(!stop.is_cancelled(), "binding preparation stopped");
        let diagnostics = if matches!(self.mcp, CodingMcp::Workspace(_)) {
            recipe.configure_workspace_mcp(cwd, stop, crate::McpDiagnostics::RetainedFile, false)?
        } else {
            Vec::new()
        };
        Ok(WorkspaceRecipe {
            application: Arc::new(recipe),
            diagnostics,
        })
    }

    fn session_retirements(&self) -> Option<crate::SessionRetirements> {
        Some(self.session_retirements.clone())
    }
    fn mcp_tools(&self) -> Option<Arc<crate::McpTools>> {
        match self.role {
            CodingRole::Main(_) => self.mcp.manager().cloned(),
            CodingRole::Subagent => None,
        }
    }

    fn owner(&self) -> Option<Arc<ApplicationOwner>> {
        match &self.role {
            CodingRole::Main(owner) => Some(owner.clone()),
            CodingRole::Subagent => None,
        }
    }

    fn resources(&self, cwd: Option<&Path>) -> Result<Resources> {
        self.host
            .resources(cwd.context("coding requires a working directory")?)
    }

    fn commands(&self, cwd: Option<&Path>) -> Result<CommandCatalog> {
        // Managed children and custom subagent recipes inherit no implicit
        // executable authority. A main coding Session, including one with a
        // read-only model loadout, may use the user's explicit commands.
        if !matches!(self.role, CodingRole::Main(_)) {
            return Ok(CommandCatalog::default());
        }
        CommandCatalog::load(
            cwd.context("coding requires a working directory")?,
            self.host.config_root(),
        )
    }

    fn plan_runtime(
        &self,
        cwd: Option<&Path>,
        model: ChatGptModel,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        self.runtime_with_selection(
            cwd.context("coding requires a working directory")?,
            &CodingModel::ChatGpt(model),
            questions,
        )
    }

    fn default_reasoning(&self) -> Result<Option<Reasoning>> {
        self.host.models().saved_default_reasoning()
    }

    fn restore_runtime(
        &self,
        cwd: Option<&Path>,
        model: &ModelRef,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        let selected = if crate::ChatGptPlan::is_saved_identity(model) {
            let plan = match self
                .chatgpt
                .as_ref()
                .filter(|plan| plan.identity() == model)
            {
                Some(plan) => plan.clone(),
                None => {
                    ChatGptModel::saved(self.host.config_root().join("chatgpt"), model.clone())?
                }
            };
            CodingModel::ChatGpt(plan)
        } else {
            self.restore_configured_model(model)?
        };
        self.runtime_with_selection(
            cwd.context("coding requires a working directory")?,
            &selected,
            questions,
        )
    }

    fn runtime(
        &self,
        cwd: Option<&Path>,
        model: Option<&ModelRef>,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        if let Some(model) = model.filter(|model| crate::ChatGptPlan::is_saved_identity(model)) {
            let plan = self
                .chatgpt
                .as_ref()
                .filter(|plan| plan.identity() == model)
                .context("Select a ChatGPT plan model with `--chatgpt PROFILE/MODEL`")?;
            return self.runtime_with_selection(
                cwd.context("coding requires a working directory")?,
                &CodingModel::ChatGpt(plan.clone()),
                questions,
            );
        }
        let selected = match model {
            Some(model) => self.host.models().resolve_identity(model)?.into(),
            None => self.host.models().choose_default(self.host.credentials())?,
        };
        self.runtime_with_selection(
            cwd.context("coding requires a working directory")?,
            &selected,
            questions,
        )
    }
}
