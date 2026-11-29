//! Application-owned assembly. Shared control never adds capabilities here.
use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
use ion_ai::{BoxFuture, ModelRef};
use ion_core::{Agent, Session, ToolOutput, ToolSelection, ToolSource};
use tokio_util::sync::CancellationToken;

use crate::{
    ChatGptModel, CommandCatalog, Host, LocalTools, QuestionCustody, Resources, Selection,
    SessionOptions, SessionSetup, SessionTarget,
};

mod owner;
mod subagent;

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
    fn runtime(
        &self,
        cwd: Option<&Path>,
        model: Option<&ModelRef>,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime>;
    /// Stable application-lifetime custody, independent of any Session's
    /// shutdown or binding. Return the same retained owner on every call;
    /// the outer application explicitly closes/joins it before its environment.
    fn owner(&self) -> Option<Arc<ApplicationOwner>> {
        None
    }
}

/// Explicit authority for direct user shell commands, separate from model tools.
pub trait UserShell: Send + Sync {
    /// Preflight before durable admission/recovery. The returned callback is
    /// cold, owns its execution route and receives Core's retained stop token.
    fn prepare(&self, command: &str) -> Result<PreparedShell>;
}

/// A nonblocking, provisional observation of bytes read from a direct shell.
pub type ShellOutputObserver = Arc<dyn Fn(ion_core::OutputStream, &[u8]) + Send + Sync>;

pub type PreparedShell = Box<
    dyn FnOnce(
            CancellationToken,
            ion_core::ArtifactSink,
            Option<ShellOutputObserver>,
        ) -> BoxFuture<'static, ToolOutput>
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
    /// Independently assembled inspection tools, or a definite refusal reason.
    pub(crate) planning_tools: Result<Arc<ion_core::ToolSet>, &'static str>,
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
            planning_tools: Err("planning is not enabled by this application"),
        }
    }
}

/// The selected route's billing authority, without credential material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelBilling {
    ApiKey,
    CustomApiKey,
    CustomEndpoint,
    ChatGptPlan(crate::auth::chatgpt::ProfileId),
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

/// A resolved coding model; plan authority is never representable as a
/// configured HTTP endpoint or API-key credential.
#[derive(Clone)]
pub enum CodingModel {
    Configured(Selection),
    ChatGpt(ChatGptModel),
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
    // A plan launch pins one exact route for subsequent reloads and rebinds.
    chatgpt: Option<ChatGptModel>,
    external_tools: Option<Arc<dyn ToolSource>>,
    mcp_tools: Option<Arc<crate::McpTools>>,
    code_mode: bool,
    selection: SelectionPolicy,
    role: CodingRole,
    processes: Arc<crate::ProcessOwner>,
    command_environment: Option<Arc<crate::CommandEnvironment>>,
    search_settings: Option<Arc<crate::SearchSettings>>,
    tool_veto: Option<Arc<crate::ToolVetoSettings>>,
    session_retirements: crate::SessionRetirements,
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
            external_tools,
            mcp_tools: None,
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

    /// Install shared MCP access and explicit user management authority.
    /// Managed children share access, not this management grant.
    pub fn with_mcp_tools(mut self, tools: Arc<crate::McpTools>) -> Self {
        self.mcp_tools = Some(tools);
        self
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

    /// Acquire the writer and prepare the initial binding off-executor. Retain the handle through
    /// Stop and join: abandoning a borrowed wait does not discard native work or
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
            let session = target.acquire(Some(&cwd))?;
            anyhow::ensure!(!stop.is_cancelled(), "binding preparation stopped");
            application.setup(
                session,
                selected,
                options.reasoning,
                options.questions,
                resources,
            )
        })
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
        let selected = selected.into();
        let mut recipe = self.clone();
        recipe.chatgpt = match &selected {
            CodingModel::ChatGpt(model) => Some(model.clone()),
            CodingModel::Configured(_) => None,
        };
        let runtime = recipe.runtime_with_selection(cwd, &selected, questions.clone())?;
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

    fn runtime_with_selection(
        &self,
        cwd: &Path,
        selected: &CodingModel,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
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
        let native = Arc::new(
            LocalTools::with_environment(cwd, environment.clone())?.with_project_instructions(),
        );
        let mut sources: Vec<Arc<dyn ToolSource>> =
            vec![native.clone(), Arc::new(crate::WebTools::new()?)];
        if let CodingModel::Configured(selected) = selected {
            sources.push(Arc::new(crate::SearchTools::coding(
                selected,
                self.host.credentials(),
                &search_settings,
            )?));
        }
        sources.push(Arc::new(crate::ProcessTools::with_environment(
            cwd,
            self.processes.clone(),
            environment.clone(),
        )?));
        if let CodingRole::Main(owner) = &self.role {
            sources.push(Arc::new(subagent::Subagent::new(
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
            sources.push(Arc::new(crate::QuestionTools::new(questions)));
        }
        sources.extend(
            self.mcp_tools
                .iter()
                .map(|tools| tools.clone() as Arc<dyn ToolSource>),
        );
        sources.extend(self.external_tools.iter().cloned());
        let selection = match &self.selection {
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
        };
        // Build the planner from trusted native registrations only. Filtering the
        // combined catalog by name could grant an external executor or refresh.
        let planning_tools = if !matches!(self.role, CodingRole::Main(_)) {
            Err("planning is not enabled by this application")
        } else if policy.is_some() {
            // A program veto is allowed to gate reads. Neither bypass it nor
            // invoke an arbitrary operator program from the planning loadout.
            Err("planning is unavailable while an operator tool veto program is configured")
        } else {
            let inspection = ["read", "ls", "find", "grep"]
                .into_iter()
                .filter(|name| selection.allows(name))
                .map(str::to_owned);
            let native: Arc<dyn ToolSource> = native.clone();
            Ok(Arc::new(
                ion_core::ToolSet::new([native]).with_selection(ToolSelection::include(inspection)),
            ))
        };
        let tools = ion_core::ToolSet::new(sources)
            .with_selection(selection)
            .with_history();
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
                let (agent, billing) = self.host.agent_with_billing(model, tools)?;
                let usage = crate::ProviderUsage::for_selection(model, self.host.credentials());
                (agent, usage, billing)
            }
            CodingModel::ChatGpt(model) => (
                model.agent_with_clock(tools, self.host.clock.clone()),
                None,
                ModelBilling::ChatGptPlan(model.profile().clone()),
            ),
        };
        Ok(ApplicationRuntime {
            agent,
            shell: Some(native),
            allow_file_attachments: true,
            processes: Some(self.processes.clone()),
            provider_usage,
            billing: Some(Arc::new(billing)),
            planning_tools,
        })
    }
}

impl Application for CodingApplication {
    fn session_retirements(&self) -> Option<crate::SessionRetirements> {
        Some(self.session_retirements.clone())
    }
    fn mcp_tools(&self) -> Option<Arc<crate::McpTools>> {
        match self.role {
            CodingRole::Main(_) => self.mcp_tools.clone(),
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

    fn runtime(
        &self,
        cwd: Option<&Path>,
        model: Option<&ModelRef>,
        questions: Option<Arc<QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        let selected = match &self.chatgpt {
            Some(pinned) => {
                anyhow::ensure!(
                    model.is_none_or(|model| model == pinned.identity()),
                    "this ChatGPT plan launch is pinned to {}/{}; relaunch with the desired Session or use `ion inspect` offline",
                    pinned.profile(),
                    pinned.identity().model
                );
                CodingModel::ChatGpt(pinned.clone())
            }
            None => {
                if let Some(model) =
                    model.filter(|model| crate::ChatGptPlan::is_saved_identity(model))
                {
                    anyhow::bail!(
                        "saved ChatGPT plan binding {}/{} requires a separate launch. Reopen this Session with `ion --session ID` to resolve its exact account, or use `ion inspect --session ID` offline.",
                        model.provider,
                        model.model
                    );
                }
                self.host
                    .models()
                    .choose(None, model.cloned(), self.host.credentials())?
                    .into()
            }
        };
        self.runtime_with_selection(
            cwd.context("coding requires a working directory")?,
            &selected,
            questions,
        )
    }
}
