use super::{Registered, ToolCatalog};
use crate::{RuntimeError, Tool, ToolError, actor::EffectTracker};
use ion_ai::ToolSpec;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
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

    /// Names already registered for the next attempt, including staged changes.
    /// Discovery can skip these without granting access to staged tools.
    pub fn registered_names(&self, identity_prefix: &str) -> Result<BTreeSet<String>, ToolError> {
        let _guard = self.register()?;
        let tools = self.lock().current().clone();
        Ok(tools
            .0
            .iter()
            .filter(|(_, entry)| entry.identity.starts_with(identity_prefix))
            .map(|(name, _)| name.clone())
            .collect())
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
                let Some(allowed) = ceiling
                    .0
                    .get(name)
                    .filter(|allowed| allowed.same_registration(entry))
                else {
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

#[cfg(test)]
use serde_json::Value;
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
