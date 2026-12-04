use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::File,
    future::Future,
    marker::PhantomData,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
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

use crate::{RuntimeError, ToolError};

/// Runs a blocking tool effect while retaining session custody until it returns.
pub async fn spawn_blocking<T: Send + 'static>(
    run: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let scope = crate::actor::EFFECT.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || {
        let _scope = scope;
        run()
    })
    .await
    .map_err(|err| ToolError::Cleanup(err.to_string()))?
}

/// Returns the active session's raw capture limit in bytes.
pub fn capture_limit() -> usize {
    crate::actor::EFFECT
        .try_with(|scope| scope.capture_limit)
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
}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>>;

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Unsafe
    }

    fn execute(&self, args: Value, ctx: ToolContext) -> ToolFuture<'_>;
}

pub struct TypedTool<A, F> {
    spec: ToolSpec,
    replay: ReplayPolicy,
    exec: F,
    args: PhantomData<fn(A)>,
}

pub fn fn_tool<A, F, Fut>(spec: ToolSpec, exec: F) -> TypedTool<A, F>
where
    A: DeserializeOwned,
    F: Fn(A, ToolContext) -> Fut + Send + Sync,
    Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
{
    TypedTool {
        spec,
        exec,
        replay: ReplayPolicy::Unsafe,
        args: PhantomData,
    }
}

impl<A, F> TypedTool<A, F> {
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
pub struct ToolCatalog(Arc<BTreeMap<String, Registered>>);

struct Registered {
    tool: Arc<dyn Tool>,
    spec: ToolSpec,
    fp: ToolFingerprint,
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
            slot.insert(Registered {
                tool,
                spec,
                fp,
                validator,
            });
        }
        Ok(Self(Arc::new(entries)))
    }

    pub fn authority(&self, model: ModelRef) -> Authority {
        Authority::new(model, self.0.values().map(|e| e.fp.clone()).collect())
    }

    pub fn specs(&self) -> impl ExactSizeIterator<Item = &ToolSpec> {
        self.0.values().map(|e| &e.spec)
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.0.get(name).map(|e| e.tool.as_ref())
    }

    pub fn validate(&self, name: &str, args: &Value) -> Result<(), ToolError> {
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
