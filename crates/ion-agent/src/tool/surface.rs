use std::collections::BTreeMap;

use ion_ai::{ReplaySource, ToolSpec, WireFormat};

use crate::{ModelProvider, ToolCatalog};

/// Read-only view of one policy-bound attempt. The catalog handle's staged
/// registrations are discovery-only until activation; never read them here.
#[derive(Clone, Copy)]
pub struct ToolSurface<'a> {
    active: &'a ToolCatalog,
    reserved: &'a BTreeMap<String, ToolSpec>,
}

impl<'a> ToolSurface<'a> {
    pub(crate) fn new(active: &'a ToolCatalog, reserved: &'a BTreeMap<String, ToolSpec>) -> Self {
        Self { active, reserved }
    }

    /// Direct model calls, excluding disabled declarations.
    pub fn direct(self) -> impl ExactSizeIterator<Item = &'a ToolSpec> {
        self.active.specs()
    }

    pub fn has(self, name: &str) -> bool {
        self.active.spec(name).is_some()
    }

    /// Compaction controls the enclosing turn. This restriction also applies
    /// to callers that invoke by name without consulting discovery.
    pub(crate) fn direct_only(self, name: &str) -> bool {
        matches!(name, "compact" | "reply")
    }

    /// The caller's own name is hidden from discovery, not a blanket ban
    /// on recursion by SDK tools. Listing and schema lookup agree.
    fn discoverable(self, caller: &str, name: &str) -> bool {
        caller != name && !self.direct_only(name)
    }

    pub fn nested_spec(self, caller: &str, name: &str) -> Option<&'a ToolSpec> {
        self.active
            .spec(name)
            .filter(|_| self.discoverable(caller, name))
    }

    pub fn nested(self, caller: &str) -> impl Iterator<Item = &'a ToolSpec> {
        self.direct()
            .filter(move |s| self.discoverable(caller, &s.name))
    }

    fn native_mask(
        self,
        source: &ReplaySource,
        provider: &dyn ModelProvider,
    ) -> Option<WireFormat> {
        use WireFormat::*;
        let api = source.api?;
        if (api != Anthropic && self.reserved.is_empty())
            || source.scope.is_none()
            || !provider.supports_tool_mask(&source.model.model.0)
        {
            return None;
        }
        match api {
            Responses | Anthropic => Some(api),
            Gemini => self
                .direct()
                .chain(self.reserved.values())
                .all(ion_ai::codec::gemini::maskable)
                .then_some(api),
            _ => None,
        }
    }

    pub(crate) fn declarations(
        self,
        source: &ReplaySource,
        provider: &dyn ModelProvider,
    ) -> (Vec<ToolSpec>, Vec<String>, Option<WireFormat>) {
        let mask = self.native_mask(source, provider);
        let mut tools: Vec<_> = self.direct().cloned().collect();
        let mut disabled = Vec::new();
        if mask.is_some() {
            for spec in self.reserved.values().filter(|spec| !self.has(&spec.name)) {
                tools.push(spec.clone());
                disabled.push(spec.name.clone());
            }
            // Toggling a reserved tool must not move its cached declaration.
            if !disabled.is_empty() {
                tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            }
        }
        (tools, disabled, mask)
    }
}
