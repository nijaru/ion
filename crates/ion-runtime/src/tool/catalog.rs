use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::{Arc, Mutex},
};

use ion_core::{Authority, ReplayPolicy, ToolFingerprint};
use ion_wire::{ModelRef, ToolSpec};
use jsonschema::{
    Validator,
    error::{TypeKind, ValidationErrorKind},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::toolbox::Toolbox;
use crate::{RuntimeError, Tool, ToolError, actor::EffectTracker};

#[derive(Default)]
struct State {
    active: ToolCatalog,
    staged: Option<Arc<ToolCatalog>>,
}

impl State {
    fn current(&self) -> &ToolCatalog {
        self.staged.as_deref().unwrap_or(&self.active)
    }
}

/// Session handles track the active catalog. Tool handles read the frozen
/// attempt and can only begin writes while their own call is running.
#[derive(Clone, Default)]
pub struct CatalogHandle {
    state: Arc<Mutex<State>>,
    ceiling: Option<ToolCatalog>,
    scope: Option<(ToolCatalog, EffectTracker)>,
}

impl CatalogHandle {
    pub(crate) fn new(active: ToolCatalog) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                active,
                staged: None,
            })),
            ceiling: None,
            scope: None,
        }
    }

    pub(crate) fn restricted(tools: ToolCatalog) -> Self {
        Self {
            ceiling: Some(tools.clone()),
            ..Self::new(tools)
        }
    }

    pub(crate) fn scoped(&self, active: ToolCatalog, tracker: EffectTracker) -> Self {
        Self {
            state: self.state.clone(),
            ceiling: self.ceiling.clone(),
            scope: Some((active, tracker)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn register(&self) -> Result<Option<crate::actor::EffectGuard>, ToolError> {
        self.scope
            .as_ref()
            .map(|(_, tracker)| tracker.register())
            .transpose()
    }

    pub(crate) fn staged(&self) -> Option<Arc<ToolCatalog>> {
        self.lock().staged.clone()
    }

    pub(crate) fn publish(&self, expected: Option<&Arc<ToolCatalog>>, tools: ToolCatalog) {
        let mut state = self.lock();
        // A caller can re-stage even the same catalog while a commit is in flight.
        if let (Some(old), Some(current)) = (expected, state.staged.as_ref())
            && Arc::ptr_eq(old, current)
        {
            state.staged = None;
        }
        let retired = std::mem::replace(&mut state.active, tools);
        drop(state);
        drop(retired);
    }

    /// Returns the tools callable in this attempt, excluding staged changes.
    pub fn iter_specs(&self) -> impl ExactSizeIterator<Item = ToolSpec> {
        let active = match &self.scope {
            Some((tools, _)) => tools.clone(),
            None => self.lock().active.clone(),
        };
        active.specs().cloned().collect::<Vec<_>>().into_iter()
    }

    pub fn stage(&self, tools: ToolCatalog) -> Result<(), ToolError> {
        let _guard = self.register()?;
        self.replace(tools);
        Ok(())
    }

    pub(crate) fn replace(&self, tools: ToolCatalog) {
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
        // A tool destructor may itself access the catalog.
        let retired = self.lock().staged.replace(Arc::new(tools));
        drop(retired);
    }

    /// Merges registrations into this session's staged or current catalog.
    pub fn extend(&self, tools: Vec<Arc<dyn Tool>>) -> Result<Vec<String>, RuntimeError> {
        self.extend_checked(tools, |_| Ok(()))
    }

    /// Applies a namespace limit to the staged catalog, including extensions from this attempt.
    pub fn extend_bounded(
        &self,
        tools: Vec<Arc<dyn Tool>>,
        identity_prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>, RuntimeError> {
        self.extend_checked(tools, |next| {
            if next
                .values()
                .filter(|entry| entry.identity.starts_with(identity_prefix))
                .count()
                > limit
            {
                return Err(RuntimeError::InvalidConfig(format!(
                    "catalog limit of {limit} active tools for {identity_prefix}"
                )));
            }
            Ok(())
        })
    }

    fn extend_checked(
        &self,
        tools: Vec<Arc<dyn Tool>>,
        check: impl FnOnce(&BTreeMap<String, Arc<Registered>>) -> Result<(), RuntimeError>,
    ) -> Result<Vec<String>, RuntimeError> {
        let _guard = self.register()?;
        let tools = ToolCatalog::new(tools)?;
        let mut state = self.lock();
        let mut next = state.current().0.as_ref().clone();
        let mut accepted = Vec::new();
        for (name, entry) in tools.0.iter() {
            let entry = if let Some(ceiling) = &self.ceiling {
                let Some(allowed) = ceiling.0.get(name).filter(|allowed| {
                    allowed.identity == entry.identity
                        && allowed.spec == entry.spec
                        && allowed.fp == entry.fp
                }) else {
                    continue;
                };
                allowed
            } else {
                if next
                    .get(name)
                    .is_some_and(|old| old.identity != entry.identity)
                {
                    return Err(RuntimeError::InvalidConfig(format!(
                        "conflicting tool {name}"
                    )));
                }
                entry
            };
            next.insert(name.clone(), entry.clone());
            accepted.push(name.clone());
        }
        if !accepted.is_empty() {
            check(&next)?;
            let retired = state.staged.replace(Arc::new(ToolCatalog(Arc::new(next))));
            drop(state);
            drop(retired);
        }
        Ok(accepted)
    }

    /// Refreshes existing registrations in a namespace and retires missing names.
    pub fn reconcile(
        &self,
        identity_prefix: &str,
        mut lookup: impl FnMut(&str) -> Option<Arc<dyn Tool>>,
    ) -> Result<(), RuntimeError> {
        let _guard = self.register()?;
        let snapshot = self.lock().current().clone();
        // Host callbacks can stage more tools. Never hold the catalog locks
        // over lookup, metadata collection or schema compilation.
        let mut changes = Vec::new();
        for (name, old) in snapshot
            .0
            .iter()
            .filter(|(_, old)| old.identity.starts_with(identity_prefix))
        {
            let replacement = match lookup(name) {
                Some(tool) if tool.execution_identity() == old.identity => {
                    let spec = tool.spec();
                    if spec == old.spec {
                        continue;
                    }
                    if self.ceiling.is_none() && spec.name == *name {
                        Some(Arc::new(Registered::new(tool, spec, old.identity.clone())?))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            changes.push((old, replacement));
        }
        if changes.is_empty() {
            return Ok(());
        }
        let mut state = self.lock();
        let current = state.current();
        let mut next = None;
        for (old, replacement) in &changes {
            let name = &old.spec.name;
            if !current
                .0
                .get(name)
                .is_some_and(|entry| Arc::ptr_eq(old, entry))
            {
                continue;
            }
            let entries = next.get_or_insert_with(|| current.0.as_ref().clone());
            if let Some(entry) = replacement {
                entries.insert(name.clone(), entry.clone());
            } else {
                entries.remove(name);
            }
        }
        if let Some(next) = next {
            state.staged = Some(Arc::new(ToolCatalog(Arc::new(next))));
        }
        Ok(())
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

    pub(crate) fn with_tool(&self, tool: Arc<dyn Tool>) -> Result<Self, RuntimeError> {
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
        provider: ion_wire::ProviderId("test".into()),
        model: ion_wire::ModelId("test".into()),
    });
    assert!(original.covered_by(&saved));
    assert!(ToolCatalog::default().covered_by(&saved));
    assert!(!catalog("number", ReplayPolicy::Idempotent).covered_by(&saved));
    assert!(!catalog("string", ReplayPolicy::Unsafe).covered_by(&saved));
}

#[test]
fn refresh_keeps_concurrent_replacements_and_retires_unchanged_entries() {
    let tool = |name: &str, description: &str| -> Arc<dyn Tool> {
        let spec = ToolSpec {
            name: name.into(),
            description: description.into(),
            schema: serde_json::json!({"type":"object"}),
        };
        Arc::new(
            crate::fn_tool(spec, |_: Value, _| async {
                Ok(crate::ToolOutput::default())
            })
            .with_execution_identity("remote"),
        )
    };
    let initial = ToolCatalog::new([tool("a", "old"), tool("b", "old")]).unwrap();
    let catalog = CatalogHandle::new(initial);
    catalog
        .reconcile("remote", |name| {
            assert!(catalog.state.try_lock().is_ok());
            if name == "a" {
                catalog
                    .extend(vec![tool("a", "new"), tool("c", "added")])
                    .unwrap();
            }
            None
        })
        .unwrap();
    let next = catalog.staged().unwrap();
    assert_eq!(next.spec("a").unwrap().description, "new");
    assert!(next.spec("b").is_none());
    assert!(next.spec("c").is_some());
}

#[test]
fn publication_only_consumes_the_stage_it_prepared() {
    let catalog = CatalogHandle::default();
    let tools = ToolCatalog::default();
    catalog.stage(tools.clone()).unwrap();
    let prepared = catalog.staged().unwrap();
    catalog.stage(tools.clone()).unwrap();
    catalog.publish(Some(&prepared), tools.clone());
    let newer = catalog.staged().unwrap();
    assert!(!Arc::ptr_eq(&prepared, &newer));
    catalog.publish(Some(&newer), tools);
    assert!(catalog.staged().is_none());
}
