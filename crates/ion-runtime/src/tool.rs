mod catalog;
mod toolbox;

pub use catalog::{CatalogHandle, ToolCatalog};

use std::{
    any::TypeId, fmt, fs::File, future::Future, marker::PhantomData, path::PathBuf, pin::Pin,
    sync::Arc,
};

use ion_core::ReplayPolicy;
use ion_wire::{ImageData, ModelRef, ToolSpec};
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
        let _guard = guard;
        if scope.as_ref().is_some_and(|scope| scope.is_cancelled()) {
            return Err(ToolError::Cancelled);
        }
        run()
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

/// Maximum combined media-type and base64 bytes per tool result, separate from text.
pub const TOOL_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct ToolOutput {
    pub model_view: String,
    /// The model view was clipped, independently of raw artifact completeness.
    pub truncated: bool,
    pub raw: Option<Vec<u8>>,
    pub raw_truncated: bool,
    pub capture: Option<ToolCapture>,
    pub images: Vec<ImageData>,
    pub is_error: bool,
}

impl ToolOutput {
    pub(crate) fn bytes(&self) -> usize {
        if let Some(capture) = &self.capture {
            capture.bytes
        } else {
            self.raw.as_ref().map_or(self.model_view.len(), Vec::len)
        }
    }
}

#[derive(Debug)]
pub struct ToolCapture {
    pub file: File,
    pub bytes: usize,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub byte_budget: usize,
    pub policy: crate::policy::Policy,
    pub(crate) scope: Option<crate::actor::Scope>,
    pub(crate) compact: Option<crate::compact_tool::CompactSlot>,
    pub(crate) progress: Option<crate::actor::Progress>,
}

/// An explicit model selection replaces the parent’s route-specific settings.
#[derive(Clone)]
pub struct ResolvedModel {
    pub provider: Arc<dyn ModelProvider>,
    pub model: ModelRef,
    pub effort: Option<ion_wire::Effort>,
    pub context_window: Option<u64>,
}

impl ResolvedModel {
    pub fn new(provider: Arc<dyn ModelProvider>, model: ModelRef) -> Self {
        Self {
            provider,
            model,
            effort: None,
            context_window: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct ChildSession {
    pub prompt: String,
    pub cwd: Option<PathBuf>,
    pub memory: bool,
    pub tools: Option<Vec<String>>,
    pub system_prefix: Option<String>,
    pub model: Option<ResolvedModel>,
    pub max_steps: Option<u32>,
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
            .field("cwd", &self.cwd)
            .field("memory", &self.memory)
            .field("tools", &self.tools)
            .field("system_prefix", &self.system_prefix)
            .field("model", &self.model.as_ref().map(|route| &route.model))
            .field("max_steps", &self.max_steps)
            .field("resume", &self.resume)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ChildOutcome {
    pub child_id: String,
    pub summary: TurnSummary,
    pub journal: Option<PathBuf>,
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

    pub fn active_tools(&self) -> Option<&ToolCatalog> {
        self.scope.as_ref().map(|scope| &scope.profile().tools)
    }

    pub async fn spawn_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
    ) -> Result<T, ToolError> {
        blocking(self.scope.as_ref(), run).await
    }

    pub async fn spawn_child(&self, spec: ChildSession) -> Result<ChildOutcome, RuntimeError> {
        let scope = self.scope.as_ref().ok_or_else(|| {
            RuntimeError::InvalidConfig("child session requires a runtime tool context".into())
        })?;
        scope.child(spec).await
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

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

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

    /// Allows this call to run alongside other opted-in calls in the same batch.
    /// Concurrency safety is independent of replay safety.
    fn parallel(&self) -> bool {
        false
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_>;
}

pub struct TypedTool<A, F> {
    spec: ToolSpec,
    replay: ReplayPolicy,
    identity: String,
    policy: Option<crate::Policy>,
    exec: F,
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
        replay: ReplayPolicy::Unsafe,
        identity: format!("{:?}", TypeId::of::<F>()),
        policy: None,
        args: PhantomData,
    }
}

impl<A, F> TypedTool<A, F> {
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
            Ok(args) => {
                let budget = ctx.scope.as_ref().map(|_| ctx.byte_budget);
                let run = (self.exec)(args, ctx);
                Box::pin(async move {
                    let mut out = run.await?;
                    if let Some(limit) = budget {
                        out.bound_view(limit);
                    }
                    Ok(out)
                })
            }
            Err(err) => Box::pin(std::future::ready(Err(ToolError::InvalidArgs(format!(
                "arguments do not match the tool input type: {err}"
            ))))),
        }
    }
}
