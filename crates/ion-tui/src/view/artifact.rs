use std::collections::{HashMap, VecDeque};

use ion_core::{ArtifactId, ArtifactRef, Item, ItemId, ItemKind};

pub(crate) const LIMIT: usize = 64 * 1024;

pub(crate) struct Preview {
    pub text: String,
    pub tail: Option<String>,
    pub clipped: bool,
}

#[derive(Default)]
pub(crate) struct Artifacts {
    values: HashMap<ArtifactId, Option<Preview>>,
    order: VecDeque<ArtifactId>,
    requests: VecDeque<Request>,
    pending: Option<ArtifactId>,
    enabled: bool,
}

impl Artifacts {
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    pub fn get(&self, id: &ArtifactId) -> Option<&Preview> {
        self.values.get(id).and_then(Option::as_ref)
    }

    pub fn known(&self, id: &ArtifactId) -> bool {
        self.values.contains_key(id) || self.pending.as_ref() == Some(id)
    }

    pub fn request(&mut self, req: Request) -> bool {
        let a = &req.artifact;
        if !self.enabled || self.values.contains_key(&a.id) {
            return false;
        }
        if self.pending.as_ref() != Some(&a.id)
            && !self.requests.iter().any(|r| r.artifact.id == a.id)
        {
            self.requests.push_back(req);
        }
        true
    }

    pub fn next(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }

    pub fn start(&mut self, req: &Request) {
        self.pending = Some(req.artifact.id.clone());
    }

    pub fn insert(&mut self, id: ArtifactId, preview: Option<Preview>) {
        self.pending = None;
        if self.values.insert(id.clone(), preview).is_some() {
            self.order.retain(|old| *old != id);
        }
        self.order.push_back(id);
        if self.order.len() > 256
            && let Some(old) = self.order.pop_front()
        {
            self.values.remove(&old);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Request {
    pub item: ItemId,
    pub artifact: ArtifactRef,
    pub bash: bool,
}

impl Request {
    pub fn is_edit(item: &Item) -> bool {
        matches!(&item.kind, ItemKind::Tool { tool, status: ion_core::ToolStatus::Ok, .. } if tool == "edit")
    }

    pub fn for_item(item: &Item) -> Option<Self> {
        let ItemKind::Tool {
            artifact: Some(artifact),
            tool,
            ..
        } = &item.kind
        else {
            return None;
        };
        Some(Self {
            item: item.id,
            artifact: artifact.clone(),
            bash: tool == "bash",
        })
    }
}
