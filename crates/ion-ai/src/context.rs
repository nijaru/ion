use crate::{Effort, ReplaySource, Request, ToolSpec};
use serde::{Deserialize, Serialize};

/// The model-facing request envelope, never an executable tool registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelContext {
    pub source: ReplaySource,
    pub system: Vec<String>,
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<String>,
    /// Active for nested calls, but not declared as top-level functions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub validated_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline_settings: bool,
    pub effort: Option<Effort>,
    pub max_output: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextChange {
    Checkpoint(ModelContext),
    Update {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<Vec<String>>,
        removed: Vec<String>,
        declared: Vec<ToolSpec>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        disabled: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        nested: Vec<String>,
        effort: Option<Effort>,
        max_output: u32,
    },
}

impl ModelContext {
    /// Project from the last committed envelope plus exactly the edit to be journaled.
    /// A new route starts a checkpoint, never a replay of the previous route's tools.
    pub fn reconcile(self, previous: Option<&Self>) -> Option<(Self, Option<ContextChange>)> {
        let Some(change) = self.change(previous) else {
            return Some((self, None));
        };
        let next = change.apply(previous)?;
        (next == self).then_some((next, Some(change)))
    }

    fn change(&self, previous: Option<&Self>) -> Option<ContextChange> {
        let Some(old) = previous.filter(|p| {
            p.source == self.source
                && p.inline_tools == self.inline_tools
                && p.validated_tools == self.validated_tools
                && p.inline_settings == self.inline_settings
        }) else {
            return Some(ContextChange::Checkpoint(self.clone()));
        };
        if old == self {
            return None;
        }
        let removed = old
            .tools
            .iter()
            .filter(|t| find(&self.tools, &t.name).is_none())
            .map(|t| t.name.clone())
            .collect();
        let declared = self
            .tools
            .iter()
            .filter(|t| find(&old.tools, &t.name) != Some(*t))
            .cloned()
            .collect();
        Some(ContextChange::Update {
            system: (self.system != old.system).then(|| self.system.clone()),
            removed,
            declared,
            disabled: self.disabled.clone(),
            nested: self.nested.clone(),
            effort: self.effort,
            max_output: self.max_output,
        })
    }

    pub fn is_nested(&self, name: &str) -> bool {
        self.nested.iter().any(|s| s == name)
    }

    pub fn active_tools(&self) -> impl Iterator<Item = &ToolSpec> {
        self.tools
            .iter()
            .filter(|t| !self.disabled.contains(&t.name))
    }

    pub fn request(mut self, session_id: String, history: Vec<crate::ToolPeriod>) -> Request {
        if !self.nested.is_empty() {
            self.tools.retain(|t| !self.nested.contains(&t.name));
        }
        let (tools, inactive_tools) = if self.disabled.is_empty() {
            (self.tools, Vec::new())
        } else {
            self.tools
                .into_iter()
                .partition(|t| !self.disabled.contains(&t.name))
        };
        let mut req = Request {
            model: self.source.model,
            system: self.system,
            tools,
            inactive_tools,
            tool_history: self.inline_tools.then_some(history),
            settings_history: self.inline_settings.then(Default::default),
            validated_tools: self.validated_tools,
            effort: self.effort,
            max_output: self.max_output,
            messages: Vec::new(),
            store_responses: false,
            continuation: None,
            native_summary: None,
            session_id: Some(session_id),
            cache_retention: Default::default(),
        };
        req.anchor_tools(self.source.api);
        req
    }
}

impl Request {
    fn anchor_tools(&mut self, api: Option<crate::WireFormat>) {
        if api == Some(crate::WireFormat::Anthropic)
            && self.tools.is_empty()
            && self.tool_history.as_ref().is_some_and(Vec::is_empty)
        {
            self.inactive_tools.clear();
            self.tool_history = None;
        }
    }

    /// Reset an unsent envelope for post-compaction sizing.
    pub fn reset_history(&mut self, api: Option<crate::WireFormat>) -> bool {
        let mut changed = false;
        if let Some(history) = &mut self.tool_history {
            changed = !history.is_empty();
            history.clear();
            self.anchor_tools(api);
        }
        if let Some(history) = &mut self.settings_history {
            changed |= !history.systems.is_empty() || !history.efforts.is_empty();
            *history = Default::default();
        }
        changed
    }
}

fn find<'a>(tools: &'a [ToolSpec], name: &str) -> Option<&'a ToolSpec> {
    tools
        .binary_search_by(|t| t.name.as_str().cmp(name))
        .ok()
        .map(|i| &tools[i])
}

impl ContextChange {
    pub fn apply(&self, previous: Option<&ModelContext>) -> Option<ModelContext> {
        let next = match self {
            Self::Checkpoint(ctx) => Some(ctx.clone()),
            Self::Update {
                system,
                removed,
                declared,
                disabled,
                nested,
                effort,
                max_output,
            } => {
                let mut ctx = previous?.clone();
                if let Some(system) = system {
                    ctx.system.clone_from(system);
                }
                ctx.tools.retain(|t| {
                    removed.binary_search(&t.name).is_err() && find(declared, &t.name).is_none()
                });
                ctx.tools.extend_from_slice(declared);
                ctx.tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                ctx.disabled.clone_from(disabled);
                ctx.nested.clone_from(nested);
                ctx.effort = *effort;
                ctx.max_output = *max_output;
                (ctx.change(previous).as_ref() == Some(self)).then_some(ctx)
            }
        }?;
        let native = next.source.scope.is_some()
            && match next.source.api {
                Some(crate::WireFormat::Anthropic) => {
                    !next.validated_tools && (next.inline_tools || next.disabled.is_empty())
                }
                Some(crate::WireFormat::Gemini) => {
                    next.validated_tools && !next.inline_tools && !next.inline_settings
                }
                Some(crate::WireFormat::Responses) => {
                    !next.validated_tools && (!next.inline_tools || next.inline_settings)
                }
                _ => false,
            };
        if !native
            && (next.inline_settings
                || next.inline_tools
                || next.validated_tools
                || !next.disabled.is_empty())
            || !next.tools.windows(2).all(|w| w[0].name < w[1].name)
            || !next.nested.windows(2).all(|w| w[0] < w[1])
            || next.nested.iter().any(|name| {
                find(&next.tools, name).is_none() || next.disabled.binary_search(name).is_ok()
            })
            || !next.disabled.windows(2).all(|w| w[0] < w[1])
            || next
                .disabled
                .iter()
                .any(|name| find(&next.tools, name).is_none())
        {
            return None;
        }
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModelId, ModelRef, ProviderId, ReplayScope};

    fn context() -> ModelContext {
        ModelContext {
            source: ReplaySource {
                model: ModelRef {
                    provider: ProviderId("p".into()),
                    model: ModelId("m".into()),
                },
                api: None,
                scope: None,
            },
            system: vec!["first".into()],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "unique schema marker".into(),
                schema: serde_json::json!({"type":"object"}),
            }],
            disabled: vec![],
            nested: vec![],
            inline_tools: false,
            inline_settings: false,
            validated_tools: false,
            max_output: 100,
            effort: Some(Effort::High),
        }
    }

    #[test]
    fn tool_availability_does_not_depend_on_input_order() {
        let mut ctx = context();
        for name in ["a", "b", "c", "d"] {
            ctx.tools.push(ToolSpec {
                name: name.into(),
                ..ctx.tools[0].clone()
            });
        }
        ctx.disabled = vec!["d".into(), "b".into()];
        ctx.nested = vec!["c".into(), "a".into()];
        let ctx: ModelContext = serde_json::from_value(serde_json::to_value(ctx).unwrap()).unwrap();
        assert!(ctx.is_nested("a") && ctx.is_nested("c"));
        assert_eq!(
            ctx.active_tools()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["read", "a", "c"]
        );
        let req = ctx.request("session".into(), vec![]);
        assert_eq!(req.tools, context().tools);
        assert_eq!(
            req.inactive_tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["b", "d"]
        );
    }

    #[test]
    fn instructions_do_not_redeclare_tools_and_scope_changes_start_over() {
        let old = context();
        let mut desired = old.clone();
        desired.system.clear();
        desired.effort = None;
        let (next, change) = desired.clone().reconcile(Some(&old)).unwrap();
        let body = serde_json::to_string(&change.unwrap()).unwrap();
        assert!(!body.contains("unique schema marker"));
        let delta: ContextChange = serde_json::from_str(&body).unwrap();
        assert_eq!(delta.apply(Some(&old)).unwrap(), next);
        assert!(delta.apply(Some(&next)).is_none());
        assert_eq!(next, desired);
        assert!(desired.clone().reconcile(Some(&next)).unwrap().1.is_none());
        desired.source.scope = Some(ReplayScope::new("changed", None));
        assert!(matches!(
            desired.reconcile(Some(&next)).unwrap().1,
            Some(ContextChange::Checkpoint(_))
        ));
    }
}
