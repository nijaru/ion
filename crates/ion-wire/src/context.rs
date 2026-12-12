use crate::{Effort, ReplaySource, Request, ToolSpec};
use serde::{Deserialize, Serialize};

/// The model-facing request envelope, never an executable tool registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelContext {
    pub source: ReplaySource,
    pub system: Vec<String>,
    pub tools: Vec<ToolSpec>,
    pub effort: Option<Effort>,
    pub max_output: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextChange {
    Checkpoint(ModelContext),
    Update {
        removed: Vec<String>,
        declared: Vec<ToolSpec>,
        effort: Option<Effort>,
        max_output: u32,
    },
}

impl ModelContext {
    pub fn change(&self, previous: Option<&Self>) -> Option<ContextChange> {
        let Some(old) = previous.filter(|p| p.source == self.source && p.system == self.system)
        else {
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
            removed,
            declared,
            effort: self.effort,
            max_output: self.max_output,
        })
    }

    pub fn envelope_bytes(&self, session_id: &str) -> usize {
        serde_json::to_vec(&self.clone().request(session_id.into(), Vec::new()))
            .map_or(usize::MAX, |buf| buf.len() - 2)
    }

    pub fn request(self, session_id: String, messages: Vec<crate::Message>) -> Request {
        Request {
            model: self.source.model,
            system: self.system,
            tools: self.tools,
            effort: self.effort,
            max_output: self.max_output,
            messages,
            continuation: None,
            session_id: Some(session_id),
        }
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
        match self {
            Self::Checkpoint(ctx) => Some(ctx.clone()),
            Self::Update {
                removed,
                declared,
                effort,
                max_output,
            } => {
                let mut ctx = previous?.clone();
                ctx.tools.retain(|t| {
                    removed.binary_search(&t.name).is_err() && find(declared, &t.name).is_none()
                });
                ctx.tools.extend_from_slice(declared);
                ctx.tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                ctx.effort = *effort;
                ctx.max_output = *max_output;
                Some(ctx)
            }
        }
    }
}
