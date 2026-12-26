mod diagnostic;
mod handle;
pub use handle::CatalogHandle;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::Arc,
};

use ion_ai::{ModelRef, ToolSpec};
use ion_session::{Authority, ReplayPolicy, ToolFingerprint};
use jsonschema::Validator;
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
    fn same_registration(&self, other: &Self) -> bool {
        self.fp == other.fp && self.spec == other.spec && self.identity == other.identity
    }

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
            implementation_hash: Sha256::digest(identity.as_bytes()).into(),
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
    pub fn validate_schema(schema: &Value) -> Result<(), String> {
        jsonschema::validator_for(schema)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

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

    pub(crate) fn retain_saved(&mut self, saved: &Authority) {
        Arc::make_mut(&mut self.0).retain(|name, _| saved.tool(name).is_some());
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

    pub(crate) fn with_tools(
        &self,
        tools: Vec<Arc<dyn Tool>>,
        policy: &crate::Policy,
    ) -> Result<Self, RuntimeError> {
        let additions = Self::new(tools)?;
        for (name, entry) in additions.0.iter() {
            if !entry.tool.supports_policy(policy) {
                return Err(RuntimeError::InvalidConfig(format!(
                    "tool {name} does not support the execution policy"
                )));
            }
            if self
                .0
                .get(name)
                .is_some_and(|old| !old.same_registration(entry))
            {
                return Err(RuntimeError::InvalidConfig(format!(
                    "conflicting tool {name}"
                )));
            }
        }
        Ok(self.overlay(additions))
    }

    pub(crate) fn without_tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        for tool in tools {
            Arc::make_mut(&mut self.0).remove(&tool.spec().name);
        }
        self
    }

    pub fn authority(&self, model: ModelRef) -> Authority {
        self.scoped_authority(model, [0; 32])
    }

    pub(crate) fn receives_messages(&self) -> bool {
        self.0.values().any(|entry| entry.tool.receives_messages())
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
        e.validator
            .validate(args)
            .map_err(|err| diagnostic::invalid_args(&e.spec.schema, err))
    }
}
