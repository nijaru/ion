use std::collections::{HashMap, VecDeque};

use ion_session::{ArtifactRef, Item, ItemId, ItemKind};

pub(super) const CAPACITY: usize = 256;
pub(crate) const LIMIT: usize = 64 * 1024;
pub(crate) const TAIL: usize = 8 * 1024;

#[derive(Clone)]
pub(crate) struct Preview {
    pub text: String,
    pub tail: Option<String>,
    pub clipped: bool,
}

#[derive(Default)]
pub(crate) struct Artifacts {
    // A shared capture can have different preview policies and cached layouts
    // per transcript item. The viewport scopes these IDs to one session.
    values: HashMap<ItemId, Option<Preview>>,
    order: VecDeque<ItemId>,
    requests: VecDeque<Request>,
    pending: Option<ItemId>,
    enabled: bool,
}

impl Artifacts {
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    pub fn get(&self, id: &ItemId) -> Option<&Preview> {
        self.values.get(id).and_then(Option::as_ref)
    }

    pub fn request(&mut self, req: Request) -> bool {
        if !self.enabled || self.values.contains_key(&req.item) {
            return false;
        }
        if self.pending != Some(req.item) && !self.requests.iter().any(|r| r.item == req.item) {
            self.requests.push_back(req);
        }
        true
    }

    pub fn next(&mut self) -> Option<Request> {
        let req = self.requests.pop_front()?;
        self.pending = Some(req.item);
        Some(req)
    }

    pub fn insert(&mut self, id: ItemId, preview: Option<Preview>) {
        self.pending = None;
        if self.values.insert(id, preview).is_some() {
            self.order.retain(|old| *old != id);
        }
        self.order.push_back(id);
        if self.order.len() > CAPACITY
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
