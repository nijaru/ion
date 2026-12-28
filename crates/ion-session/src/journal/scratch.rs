use std::{collections::BTreeMap, fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One private, bounded Code Mode snapshot. A successful tool result replaces
/// it atomically. Head clones and read-only scripts share the committed map.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Scratchpad(Arc<BTreeMap<String, Value>>);

impl fmt::Debug for Scratchpad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scratchpad")
            .field("keys", &self.0.len())
            .finish()
    }
}

impl super::Entry {
    /// Incremental folds and detached snapshots must accept the same updates.
    pub(crate) fn scratch_update(&self) -> Result<Option<&Scratchpad>, super::JournalError> {
        let Self::ToolResult {
            scratch: Some(next),
            tool,
            status,
            ..
        } = self
        else {
            return Ok(None);
        };
        if tool != "codemode" || *status != crate::ToolStatus::Ok {
            return Err(super::transition("invalid scratchpad update"));
        }
        next.validate().map_err(super::transition)?;
        Ok(Some(next))
    }
}

impl Scratchpad {
    pub fn load(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    pub fn store(mut self, key: String, value: Value) -> Result<Self, &'static str> {
        let map = Arc::make_mut(&mut self.0);
        if value.is_null() {
            map.remove(&key);
        } else {
            map.insert(key, value);
        }
        self.validate()?;
        Ok(self)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.0.len() > 128 || self.0.keys().any(|key| key.is_empty() || key.len() > 256) {
            return Err("scratchpad allows 128 nonempty keys of up to 256 bytes");
        }
        if !serde_json::to_vec(self).is_ok_and(|bytes| bytes.len() <= 128 * 1024) {
            return Err("scratchpad exceeds 128 KiB");
        }
        Ok(())
    }
}
