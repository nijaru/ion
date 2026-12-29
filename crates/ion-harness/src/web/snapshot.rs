use super::{
    ToolError, failed,
    fetch::{Format, Request},
    invalid,
};
use ion_session::SessionId;
use reqwest::StatusCode;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::Instant;
use url::Url;
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(15 * 60);
const MAX_BYTES: usize = 16 << 20;

pub(super) struct Document {
    pub source: Url,
    pub url: Url,
    pub format: Format,
    pub readable: bool,
    pub output: Format,
    pub status: StatusCode,
    pub content: String,
}
pub(super) struct Snapshot {
    pub id: Uuid,
    pub doc: Document,
    owner: Option<SessionId>,
    created: Instant,
    bytes: usize,
}
#[derive(Default)]
pub(super) struct SnapshotStore(Mutex<VecDeque<Arc<Snapshot>>>);
impl SnapshotStore {
    fn live(&self) -> MutexGuard<'_, VecDeque<Arc<Snapshot>>> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|s| s.created.elapsed() < TTL);
        entries
    }
    pub fn retain(
        &self,
        mut doc: Document,
        owner: Option<&SessionId>,
    ) -> Result<Arc<Snapshot>, ToolError> {
        doc.content.shrink_to_fit();
        let bytes = doc.content.capacity()
            + doc.source.as_str().len()
            + doc.url.as_str().len()
            + size_of::<Snapshot>();
        if bytes > MAX_BYTES {
            return Err(failed("Extraction too large to retain"));
        }
        let mut entries = self.live();
        while entries.len() >= 8
            || entries.iter().map(|s| s.bytes).sum::<usize>() + bytes > MAX_BYTES
        {
            entries.pop_front();
        }
        let snapshot = Arc::new(Snapshot {
            id: Uuid::new_v4(),
            doc,
            owner: owner.cloned(),
            created: Instant::now(),
            bytes,
        });
        entries.push_back(snapshot.clone());
        Ok(snapshot)
    }
    pub fn read(
        &self,
        id: &str,
        source: &Url,
        r: &Request,
        owner: Option<&SessionId>,
    ) -> Result<Arc<Snapshot>, ToolError> {
        let id = Uuid::parse_str(id).map_err(|_| invalid("Invalid snapshot_id"))?;
        let entry = self.live().iter()
            .find(|s| s.id == id && s.owner.as_ref() == owner)
            .cloned().ok_or_else(|| {
                failed("Snapshot unknown, expired or evicted; fetch without snapshot_id for a fresh extraction")
            })?;
        if &entry.doc.source != source {
            return Err(invalid(
                "Snapshot URL must match the original requested URL, not the redirected URL",
            ));
        }
        if r.format.is_some_and(|f| f != entry.doc.format)
            || r.readable.is_some_and(|b| b != entry.doc.readable)
        {
            return Err(invalid(
                "Snapshot extraction controls differ; omit format and readable to reuse the snapshot",
            ));
        }
        Ok(entry)
    }
}
