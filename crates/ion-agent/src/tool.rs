mod output;
pub use output::{ToolOutcome, ToolOutput};
mod catalog;

pub use catalog::{CatalogHandle, ToolCatalog};
mod surface;
pub use surface::ToolSurface;

use std::{
    any::TypeId, fmt, fs::File, future::Future, marker::PhantomData, path::PathBuf, pin::Pin,
    sync::Arc,
};

use ion_ai::{ModelRef, ToolSpec};
use ion_session::ReplayPolicy;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{ModelProvider, RuntimeError, ToolError, TurnSummary};

/// Runs a blocking tool effect while retaining session custody until it returns.
pub async fn spawn_blocking<T: Send + 'static>(
    run: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let scope = crate::actor::EFFECT.try_with(Clone::clone).ok();
    blocking(scope.as_ref(), run).await
}

async fn blocking<T: Send + 'static>(
    scope: Option<&crate::actor::Scope>,
    run: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let guard = scope.map(|s| s.tracker().register()).transpose()?;
    let scope = scope.cloned();
    tokio::task::spawn_blocking(move || {
        if scope.as_ref().is_some_and(|scope| scope.is_cancelled()) {
            return Err(ToolError::Cancelled);
        }
        let result = run();
        match guard {
            Some(guard) => guard.finish(result),
            None => result,
        }
    })
    .await
    .map_err(|err| ToolError::Cleanup(err.to_string()))?
}

/// Returns the active session's raw capture limit in bytes.
pub fn capture_limit() -> usize {
    crate::actor::EFFECT
        .try_with(|scope| scope.capture_limit())
        .unwrap_or(32 * 1024 * 1024)
}

pub struct ToolCapture {
    pub file: File,
    pub bytes: usize,
    pub complete: bool,
    pub(crate) on_collect: Option<Box<dyn FnOnce() -> Result<(), ToolError> + Send>>,
}

impl ToolCapture {
    pub fn new(file: File, bytes: usize, complete: bool) -> Self {
        Self {
            file,
            bytes,
            complete,
            on_collect: None,
        }
    }

    /// Retain a temporary resource only when a managed result is claimed.
    /// The callback must not block. Abandoned results drop it without calling it.
    pub fn on_collect(&mut self, retain: impl FnOnce() -> Result<(), ToolError> + Send + 'static) {
        self.on_collect = Some(Box::new(retain));
    }
}

impl fmt::Debug for ToolCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCapture")
            .field("file", &self.file)
            .field("bytes", &self.bytes)
            .field("complete", &self.complete)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub byte_budget: usize,
    pub policy: crate::policy::Policy,
    pub(crate) scope: Option<crate::actor::Scope>,
    /// Only direct Code Mode calls can replace this session's scratchpad.
    pub scratch: Option<ion_session::Scratchpad>,
    pub(crate) compact: Option<crate::compact_tool::CompactSlot>,
    pub(crate) progress: Option<crate::actor::Progress>,
}

/// A host's configured routes. Discovery exposes only model-facing metadata.
pub trait SubagentRoutes: Send + Sync {
    fn resolve(&self, id: &str) -> Result<ResolvedModel, String>;
    fn list(&self) -> Vec<SubagentModelInfo>;
}

pub struct SubagentModelInfo {
    pub id: String,
    pub efforts: Vec<ion_ai::Effort>,
    pub default_effort: Option<ion_ai::Effort>,
    pub active: bool,
}

/// An explicit model selection replaces the parent’s route-specific settings.
#[derive(Clone)]
pub struct ResolvedModel {
    pub provider: Arc<dyn ModelProvider>,
    pub model: ModelRef,
    pub effort: Option<ion_ai::Effort>,
    pub context_window: Option<u64>,
    pub max_output: Option<u32>,
}

impl ResolvedModel {
    pub fn new(provider: Arc<dyn ModelProvider>, model: ModelRef) -> Self {
        Self {
            provider,
            model,
            effort: None,
            context_window: None,
            max_output: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct ChildSession {
    pub prompt: String,
    /// Optional display name. Never used to address the run.
    pub label: Option<String>,
    pub cwd: Option<PathBuf>,
    pub memory: bool,
    /// Copy the parent's settled history into a new child, never its live turn.
    pub fork: bool,
    /// Require a final object matching this JSON Schema for this invocation.
    pub schema: Option<Value>,
    /// Explicit subset of the parent's tools. Omission grants only the host's
    /// `max_tools` defaults (none unless specified), intersected on resume.
    pub tools: Option<Vec<String>>,
    /// Upper bound on active parent tools (for example, read-only mode) that
    /// still allows a resumed child to intersect its previously saved tool names.
    pub max_tools: Option<Vec<String>>,
    pub system_prefix: Option<String>,
    pub model: Option<ResolvedModel>,
    /// Rebind a saved model only after verifying the child's journal and parent.
    pub routes: Option<Arc<dyn SubagentRoutes>>,
    /// Overrides the inherited or resolved effort for this invocation only.
    pub effort: Option<ion_ai::Effort>,
    pub resume: Option<String>,
}

impl ChildSession {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            ..Self::default()
        }
    }
}

impl fmt::Debug for ChildSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildSession")
            .field("prompt", &self.prompt)
            .field("label", &self.label)
            .field("cwd", &self.cwd)
            .field("memory", &self.memory)
            .field("fork", &self.fork)
            .field("schema", &self.schema)
            .field("tools", &self.tools)
            .field("max_tools", &self.max_tools)
            .field("system_prefix", &self.system_prefix)
            .field("model", &self.model.as_ref().map(|route| &route.model))
            .field("effort", &self.effort)
            .field("resume", &self.resume)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum ChildCompletion {
    Finished(TurnSummary),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct ChildOutcome {
    pub child_id: String,
    pub completion: ChildCompletion,
    pub journal: Option<PathBuf>,
    pub close: crate::CloseReport,
}

impl ChildOutcome {
    pub fn summary(&self) -> Option<&TurnSummary> {
        match &self.completion {
            ChildCompletion::Finished(summary) => Some(summary),
            ChildCompletion::Cancelled => None,
        }
    }
}

impl ToolContext {
    pub fn new(cwd: PathBuf, cancel: CancellationToken, byte_budget: usize) -> Self {
        Self {
            cwd,
            cancel,
            byte_budget,
            policy: crate::policy::Policy::default(),
            scope: None,
            compact: None,
            scratch: None,
            progress: None,
        }
    }

    pub fn observes_output(&self) -> bool {
        self.progress.is_some() && !self.cancel.is_cancelled()
    }

    /// Replaces the current provisional output preview. Never changes the committed tool result.
    pub fn report_output(&self, text: &str) {
        if let Some(out) = &self.progress
            && !self.cancel.is_cancelled()
        {
            out.report(text);
        }
    }

    /// Clones keep the frozen view, not permission to write after the call ends.
    pub fn catalog(&self) -> Option<&crate::CatalogHandle> {
        self.scope.as_ref().map(crate::actor::Scope::catalog)
    }

    /// The executing session, including when a child inherits a tool instance.
    pub fn session_id(&self) -> Option<&ion_session::SessionId> {
        self.scope.as_ref().map(crate::actor::Scope::session)
    }

    pub fn active_model(&self) -> Option<&ModelRef> {
        self.scope.as_ref().map(|s| &s.profile().model)
    }

    pub fn active_tools(&self) -> Option<ToolSurface<'_>> {
        self.scope.as_ref().map(|scope| scope.profile().surface())
    }

    pub async fn spawn_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
    ) -> Result<T, ToolError> {
        let cancel = self.cancel.clone();
        blocking(self.scope.as_ref(), move || {
            // The context can be cancelled while waiting for a worker, even
            // when an SDK caller constructed it without a session scope.
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            run()
        })
        .await
    }

    /// A persisted child that fails after opening returns [`RuntimeError::SavedChild`].
    /// Refusals before the child is bound never expose an unverified journal.
    pub async fn spawn_child(&self, spec: ChildSession) -> Result<ChildOutcome, RuntimeError> {
        let scope = self.scope.as_ref().ok_or_else(|| {
            RuntimeError::InvalidConfig("child session requires a runtime tool context".into())
        })?;
        let run = scope
            .launch_child(spec, self.progress.clone(), None)
            .await?;
        run.wait().await.map(Arc::unwrap_or_clone)
    }

    /// Transfer this run to the session. The report is committed before the
    /// parent can see it; dropping the launch receipt does not cancel the run.
    pub async fn delegate(
        &self,
        spec: ChildSession,
        render: fn(Result<&ChildOutcome, &crate::SavedChildError>, usize) -> ToolOutput,
    ) -> Result<crate::Delegation, RuntimeError> {
        self.scope
            .as_ref()
            .ok_or_else(|| {
                RuntimeError::InvalidConfig("delegation requires a runtime tool context".into())
            })?
            .launch_child(spec, None, Some(render))
            .await
    }

    pub fn delegations(&self) -> Result<Vec<crate::Delegation>, ToolError> {
        self.scope
            .as_ref()
            .ok_or_else(|| {
                ToolError::InvalidArgs("delegation requires a runtime tool context".into())
            })?
            .delegations()
    }

    pub async fn invoke_tool(
        &self,
        name: impl Into<String>,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let scope = self.scope.as_ref().ok_or_else(|| {
            ToolError::InvalidArgs("nested tool requires a runtime tool context".into())
        })?;
        scope.invoke(name.into(), args).await
    }
}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>>;

/// A tool may narrow its grants for a child on another model connection.
pub enum ChildBinding {
    Inherit,
    Omit,
    Replace(Arc<dyn Tool>),
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Pure, bounded description for history and compaction. Arguments can be
    /// invalid (including rejected proposals). Never grants execution authority.
    fn facts(&self, _args: &Value) -> ion_session::ToolFacts {
        Default::default()
    }

    /// Can this direct tool collect the session's managed commands?
    fn command_controls(&self) -> bool {
        false
    }

    /// Canonicalize fresh model arguments before schema validation and approval.
    /// Must be pure and idempotent. Never applied to recorded or operator calls.
    fn prepare_args(&self, _args: &mut Value) {}

    fn execution_identity(&self) -> String {
        std::any::type_name::<Self>().into()
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Unsafe
    }

    /// Whether this trusted implementation enforces the requested execution policy.
    /// Restrictive modes reject tools without explicit support, including native tools.
    fn supports_policy(&self, policy: &crate::Policy) -> bool {
        policy.permissions == crate::HostPermissions::Unsandboxed
    }

    /// Explain why this capability is parent-only, even for an explicit child list.
    fn child_restriction(&self) -> Option<&'static str> {
        None
    }

    fn for_other_model(&self) -> ChildBinding {
        ChildBinding::Inherit
    }

    /// Opt this tool's active runs into discovery and attributed peer inputs.
    fn receives_messages(&self) -> bool {
        false
    }

    /// Opt into the shared parallel group. Override `parallel_group` instead
    /// for operations that may overlap only with a specific family of tools.
    /// Concurrency safety is independent of replay safety.
    fn parallel(&self) -> bool {
        false
    }

    /// Only consecutive calls with the same group key may overlap.
    /// None is a barrier, including between two calls to the same tool.
    /// The session actor also uses a barrier if this scheduling hint unwinds.
    fn parallel_group(&self) -> Option<&'static str> {
        self.parallel().then_some("default")
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_>;
}

pub struct TypedTool<A, F> {
    spec: ToolSpec,
    replay: ReplayPolicy,
    identity: String,
    policy: Option<crate::Policy>,
    exec: F,
    facts: fn(&Value) -> ion_session::ToolFacts,
    command_controls: bool,
    args: PhantomData<fn(A)>,
}

pub fn fn_tool<A, F, Fut>(spec: ToolSpec, exec: F) -> TypedTool<A, F>
where
    A: DeserializeOwned,
    F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    TypedTool {
        spec,
        exec,
        facts: |_| Default::default(),
        command_controls: false,
        replay: ReplayPolicy::Unsafe,
        identity: format!("{:?}", TypeId::of::<F>()),
        policy: None,
        args: PhantomData,
    }
}

impl<A, F> TypedTool<A, F> {
    pub fn with_facts(mut self, facts: fn(&Value) -> ion_session::ToolFacts) -> Self {
        self.facts = facts;
        self
    }

    pub fn with_command_controls(mut self) -> Self {
        self.command_controls = true;
        self
    }

    /// Bind a trusted implementation that enforces exactly this launch policy.
    pub fn with_execution_policy(mut self, policy: crate::Policy) -> Self {
        self.policy = Some(policy);
        self
    }

    pub fn with_execution_identity(mut self, id: impl Into<String>) -> Self {
        self.identity = id.into();
        self
    }

    pub fn with_replay(mut self, replay: ReplayPolicy) -> Self {
        self.replay = replay;
        self
    }
}

impl<A, F, Fut> Tool for TypedTool<A, F>
where
    A: DeserializeOwned,
    F: Fn(A, ToolContext) -> Fut + Send + Sync,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    fn supports_policy(&self, policy: &crate::Policy) -> bool {
        match &self.policy {
            Some(bound) => bound == policy,
            None => policy.permissions == crate::HostPermissions::Unsandboxed,
        }
    }

    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        (self.facts)(args)
    }

    fn command_controls(&self) -> bool {
        self.command_controls
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn execution_identity(&self) -> String {
        self.identity.clone()
    }

    fn replay(&self) -> ReplayPolicy {
        self.replay
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_> {
        match serde_json::from_value(args) {
            Ok(args) => Box::pin((self.exec)(args, ctx)),
            Err(err) => Box::pin(std::future::ready(Err(ToolError::InvalidArgs(format!(
                "arguments do not match the tool input type: {err}"
            ))))),
        }
    }
}
