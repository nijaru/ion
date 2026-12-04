use std::{
    any::TypeId,
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    fs::File,
    future::Future,
    marker::PhantomData,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
};

use ion_core::{Authority, ReplayPolicy, ToolFingerprint};
use ion_wire::{ImageData, ModelRef, ToolSpec};
use jsonschema::{
    Validator,
    error::{TypeKind, ValidationErrorKind},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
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

#[derive(Debug, Default)]
pub struct ToolOutput {
    pub model_view: String,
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
    pub(crate) scope: Option<crate::actor::Scope>,
}

#[derive(Clone, Default)]
pub struct ChildSession {
    pub prompt: String,
    pub cwd: Option<PathBuf>,
    pub memory: bool,
    pub tools: Option<Vec<String>>,
    pub system: Option<String>,
    pub model: Option<(Arc<dyn ModelProvider>, ModelRef)>,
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
            .field("system", &self.system)
            .field("model", &self.model.as_ref().map(|(_, model)| model))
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
            scope: None,
        }
    }

    pub fn catalog(&self) -> Option<&crate::CatalogHandle> {
        self.scope.as_ref().map(crate::actor::Scope::catalog)
    }

    pub fn active_tools(&self) -> Option<&ToolCatalog> {
        self.scope.as_ref().map(|scope| &scope.profile().tools)
    }

    pub fn system(&self) -> &[String] {
        self.scope
            .as_ref()
            .map_or(&[], |scope| &scope.profile().system)
    }

    pub fn effects(&self) -> Option<&crate::EffectTracker> {
        self.scope.as_ref().map(crate::actor::Scope::tracker)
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

    /// Allows this call to run alongside other opted-in calls in the same batch.
    fn parallel(&self) -> bool {
        false
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_>;
}

pub struct TypedTool<A, F> {
    spec: ToolSpec,
    replay: ReplayPolicy,
    identity: String,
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
        args: PhantomData,
    }
}

impl<A, F> TypedTool<A, F> {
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
            Err(_) => Box::pin(std::future::ready(Err(ToolError::InvalidArgs(
                "arguments do not match the tool input type".into(),
            )))),
        }
    }
}

#[derive(Clone, Default)]
pub struct CatalogHandle {
    staged: Arc<Mutex<Option<ToolCatalog>>>,
    ceiling: Option<ToolCatalog>,
}

impl CatalogHandle {
    pub(crate) fn restricted(tools: ToolCatalog) -> Self {
        Self {
            ceiling: Some(tools),
            ..Self::default()
        }
    }

    pub fn stage(&self, tools: ToolCatalog) {
        let tools = match &self.ceiling {
            Some(ceiling) => ToolCatalog(Arc::new(
                ceiling
                    .0
                    .iter()
                    .filter(|(name, _)| tools.0.contains_key(*name))
                    .map(|(name, entry)| (name.clone(), entry.clone()))
                    .collect(),
            )),
            None => tools,
        };
        *self.staged.lock().unwrap_or_else(|err| err.into_inner()) = Some(tools);
    }

    pub(crate) fn take(&self) -> Option<ToolCatalog> {
        self.staged
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
    }
}

#[derive(Clone, Default)]
pub struct ToolCatalog(Arc<BTreeMap<String, Arc<Registered>>>);

struct Registered {
    tool: Arc<dyn Tool>,
    spec: ToolSpec,
    fp: ToolFingerprint,
    identity: String,
    validator: Validator,
}

impl ToolCatalog {
    pub fn new(tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Result<Self, RuntimeError> {
        let mut entries = BTreeMap::new();
        for tool in tools {
            let mut spec = tool.spec();
            if spec.name.is_empty() {
                return Err(RuntimeError::InvalidConfig("empty tool name".into()));
            }
            let Entry::Vacant(slot) = entries.entry(spec.name.clone()) else {
                return Err(RuntimeError::InvalidConfig(format!(
                    "duplicate tool {}",
                    spec.name
                )));
            };
            spec.schema.sort_all_objects();
            let fp = ToolFingerprint {
                name: spec.name.clone(),
                schema_hash: Sha256::digest(
                    serde_json::to_vec(&spec.schema)
                        .map_err(|err| RuntimeError::InvalidConfig(err.to_string()))?,
                )
                .into(),
                replay: tool.replay(),
            };
            let validator = jsonschema::validator_for(&spec.schema).map_err(|err| {
                RuntimeError::InvalidConfig(format!("{} schema: {err}", spec.name))
            })?;
            slot.insert(Arc::new(Registered {
                identity: tool.execution_identity(),
                tool,
                spec,
                fp,
                validator,
            }));
        }
        Ok(Self(Arc::new(entries)))
    }

    pub(crate) fn subset(&self, names: Vec<String>) -> Result<Self, RuntimeError> {
        let mut entries = BTreeMap::new();
        for name in names {
            let entry = self.0.get(&name).ok_or_else(|| {
                RuntimeError::InvalidConfig(format!(
                    "child tool {name:?} is not active in the parent"
                ))
            })?;
            entries.insert(name, entry.clone());
        }
        Ok(Self(Arc::new(entries)))
    }

    pub(crate) fn scoped_authority(&self, model: ModelRef, scope: [u8; 32]) -> Authority {
        Authority::new(
            model,
            self.0.values().map(|e| e.fp.clone()).collect(),
            scope,
        )
    }

    pub fn authority(&self, model: ModelRef) -> Authority {
        self.scoped_authority(model, self.implementation_hash())
    }

    pub(crate) fn implementation_hash(&self) -> [u8; 32] {
        let ids: Vec<_> = self
            .0
            .values()
            .map(|e| (&e.spec.name, &e.identity))
            .collect();
        Sha256::digest(serde_json::json!(ids).to_string()).into()
    }

    pub fn specs(&self) -> impl ExactSizeIterator<Item = &ToolSpec> {
        self.0.values().map(|e| &e.spec)
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.0.get(name).map(|e| e.tool.as_ref())
    }

    pub fn validate(&self, name: &str, args: &Value) -> Result<(), ToolError> {
        if !args.is_object() {
            return Err(ToolError::InvalidArgs(
                "tool arguments must be an object".into(),
            ));
        }
        let e = self
            .0
            .get(name)
            .ok_or_else(|| ToolError::InvalidArgs("unknown tool".into()))?;
        e.validator.validate(args).map_err(|err| {
            let path = err.instance_path().to_string();
            let path = if path.is_empty() { "/" } else { &path };
            let want = match err.kind() {
                ValidationErrorKind::Type {
                    kind: TypeKind::Single(kind),
                } => format!("expected {kind}"),
                ValidationErrorKind::Type {
                    kind: TypeKind::Multiple(kinds),
                } => {
                    let kinds: Vec<_> = kinds.iter().map(|kind| kind.to_string()).collect();
                    format!("expected {}", kinds.join(" or "))
                }
                ValidationErrorKind::Required { property } => {
                    format!("missing property {property}")
                }
                kind => format!("expected {}", kind.keyword()),
            };
            ToolError::InvalidArgs(format!("{path:.160}: {want:.160}"))
        })
    }
}
