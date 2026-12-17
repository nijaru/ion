mod handle;
pub use handle::CatalogHandle;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::Arc,
};

use ion_ai::{ModelRef, ToolSpec};
use ion_session::{Authority, ReplayPolicy, ToolFingerprint};
use jsonschema::{
    Validator,
    error::{TypeKind, ValidationErrorKind},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::toolbox::Toolbox;
use crate::{RuntimeError, Tool, ToolError};

#[derive(Clone, Default)]
pub struct ToolCatalog(Arc<BTreeMap<String, Arc<Registered>>>);

struct Registered {
    tool: Arc<dyn Tool>,
    spec: ToolSpec,
    fp: ToolFingerprint,
    identity: String,
    validator: Validator,
    toolbox: Option<Toolbox>,
}

impl Registered {
    fn new(
        tool: Arc<dyn Tool>,
        mut spec: ToolSpec,
        identity: String,
    ) -> Result<Self, RuntimeError> {
        spec.schema.sort_all_objects();
        let fp = ToolFingerprint {
            name: spec.name.clone(),
            schema_hash: spec
                .schema_hash()
                .map_err(|err| RuntimeError::InvalidConfig(err.to_string()))?,
            replay: tool.replay(),
        };
        let validator = jsonschema::validator_for(&spec.schema)
            .map_err(|err| RuntimeError::InvalidConfig(format!("{} schema: {err}", spec.name)))?;
        Ok(Self {
            toolbox: None,
            tool,
            spec,
            fp,
            identity,
            validator,
        })
    }
}

impl ToolCatalog {
    pub fn new(tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Result<Self, RuntimeError> {
        let mut entries = BTreeMap::new();
        for tool in tools {
            let spec = tool.spec();
            if spec.name.is_empty() {
                return Err(RuntimeError::InvalidConfig("empty tool name".into()));
            }
            let Entry::Vacant(slot) = entries.entry(spec.name.clone()) else {
                return Err(RuntimeError::InvalidConfig(format!(
                    "duplicate tool {}",
                    spec.name
                )));
            };
            let identity = tool.execution_identity();
            slot.insert(Arc::new(Registered::new(tool, spec, identity)?));
        }
        Ok(Self(Arc::new(entries)))
    }

    /// Offer reserved tools and a dynamic namespace through one stable function.
    /// Native masks can cover reservations even when the namespace stays nested.
    pub fn with_toolbox(mut self, prefix: Option<&'static str>) -> Result<Self, RuntimeError> {
        if prefix == Some("") || self.spec("toolbox").is_some() {
            return Err(RuntimeError::InvalidConfig(
                "invalid toolbox prefix or duplicate toolbox".into(),
            ));
        }
        let tool = Toolbox { prefix };
        let mut entry = Registered::new(Arc::new(tool), tool.spec(), tool.execution_identity())?;
        entry.toolbox = Some(tool);
        Arc::make_mut(&mut self.0).insert(entry.spec.name.clone(), Arc::new(entry));
        Ok(self)
    }

    pub(crate) fn toolbox(&self) -> Option<Toolbox> {
        self.0.get("toolbox")?.toolbox
    }

    // Filter at activation so declarations, nested discovery and the journal's
    // authority all describe the same set. Dispatch still checks each call.
    pub(crate) fn for_policy(mut self, policy: &crate::Policy) -> Self {
        if self
            .0
            .values()
            .any(|entry| !entry.tool.supports_policy(policy))
        {
            Arc::make_mut(&mut self.0).retain(|_, entry| entry.tool.supports_policy(policy));
        }
        self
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

    pub(crate) fn covered_by(&self, saved: &Authority) -> bool {
        self.0
            .values()
            .all(|entry| saved.tool(&entry.fp.name) == Some(&entry.fp))
    }

    pub(crate) fn scoped_authority(&self, model: ModelRef, scope: [u8; 32]) -> Authority {
        Authority::new(
            model,
            self.0.values().map(|e| e.fp.clone()).collect(),
            scope,
        )
    }

    pub(crate) fn overlay(&self, tools: Self) -> Self {
        let mut next = self.clone();
        if !tools.0.is_empty() {
            Arc::make_mut(&mut next.0).extend(
                tools
                    .0
                    .iter()
                    .map(|(name, tool)| (name.clone(), tool.clone())),
            );
        }
        next
    }

    pub(crate) fn with_tool(
        &self,
        tool: Arc<dyn Tool>,
        policy: &crate::Policy,
    ) -> Result<Self, RuntimeError> {
        if !tool.supports_policy(policy) {
            return Err(RuntimeError::InvalidConfig(format!(
                "tool {} does not support the execution policy",
                tool.spec().name
            )));
        }
        let mut next = self.0.as_ref().clone();
        for (name, tool) in Self::new([tool])?.0.iter() {
            if next
                .get(name)
                .is_some_and(|old| old.identity != tool.identity || old.spec != tool.spec)
            {
                return Err(RuntimeError::InvalidConfig(format!(
                    "conflicting tool {name}"
                )));
            }
            next.insert(name.clone(), tool.clone());
        }
        Ok(Self(Arc::new(next)))
    }

    pub(crate) fn without_tool(&self, name: &str) -> Self {
        let mut next = self.clone();
        Arc::make_mut(&mut next.0).remove(name);
        next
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

    /// Nested callers already have the underlying tools, not the model's
    /// portable dispatcher. Compaction controls the enclosing turn.
    pub fn direct_only(&self, name: &str) -> bool {
        name == "compact" || (name == "toolbox" && self.toolbox().is_some())
    }

    pub fn spec(&self, name: &str) -> Option<&ToolSpec> {
        self.0.get(name).map(|e| &e.spec)
    }

    pub(crate) fn replay(&self, name: &str) -> Option<ReplayPolicy> {
        self.0.get(name).map(|e| e.fp.replay)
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
                ValidationErrorKind::AdditionalProperties { unexpected } => {
                    let key = unexpected.first().map_or("", String::as_str);
                    let mut msg = format!("Unknown argument {key:?}");
                    if path.is_empty()
                        && let Some(props) = e.spec.schema["properties"].as_object()
                    {
                        let names = props.keys().take(8).map(String::as_str).collect::<Vec<_>>();
                        if !names.is_empty() && props.len() == names.len() {
                            msg.push_str(&format!(". Accepted: {}", names.join(", ")));
                        }
                    }
                    msg
                }
                ValidationErrorKind::Minimum { limit } => format!("must be at least {limit}"),
                ValidationErrorKind::Maximum { limit } => format!("must be at most {limit}"),
                ValidationErrorKind::MinLength { limit } => format!("minimum length: {limit}"),
                ValidationErrorKind::MaxLength { limit } => format!("maximum length: {limit}"),
                kind => format!("failed validation ({})", kind.keyword()),
            };
            ToolError::InvalidArgs(if path.is_empty() {
                format!("{want:.160}")
            } else {
                format!("{path:.160}: {want:.160}")
            })
        })
    }
}

#[test]
fn child_inheritance_checks_the_registered_schema_and_replay_policy() {
    let catalog = |kind: &str, replay| {
        let spec = ToolSpec {
            name: "lookup".into(),
            description: String::new(),
            schema: serde_json::json!({"type":"object","properties":{"key":{"type":kind}}}),
        };
        let tool = crate::fn_tool(spec, |_: Value, _| async {
            Ok(crate::ToolOutput::default())
        })
        .with_replay(replay);
        ToolCatalog::new([Arc::new(tool) as Arc<dyn Tool>]).unwrap()
    };
    let original = catalog("string", ReplayPolicy::Idempotent);
    let saved = original.authority(ModelRef {
        provider: ion_ai::ProviderId("test".into()),
        model: ion_ai::ModelId("test".into()),
    });
    assert!(original.covered_by(&saved));
    assert!(ToolCatalog::default().covered_by(&saved));
    assert!(!catalog("number", ReplayPolicy::Idempotent).covered_by(&saved));
    assert!(!catalog("string", ReplayPolicy::Unsafe).covered_by(&saved));
}
