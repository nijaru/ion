use std::path::PathBuf;

/// A listed journal and the revision the caller selected. Recheck under the writer lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTarget {
    /// Use the same canonical parent as `SessionClient::history_path` for an open journal.
    pub path: PathBuf,
    pub id: ion_session::SessionId,
    pub rev: ion_session::Seq,
    pub named: bool,
    /// Workspace recorded at the listed revision, even in an all-folders listing.
    pub workspace: Option<String>,
}

impl SessionTarget {
    pub fn is_current(&self, session: &ion_agent::SessionClient) -> bool {
        session.id() == &self.id && session.history_path() == Some(self.path.as_path())
    }

    pub fn creation_key(&self) -> Option<&str> {
        // Ion IDs are UUIDv7, including the UUID after a fork prefix. Keep
        // untimed host IDs in activity order rather than guessing from mtime.
        let id = self.id.0.strip_prefix("fork-").unwrap_or(&self.id.0);
        (id.len() == 36 && id.as_bytes()[14] == b'7').then_some(id)
    }
}
