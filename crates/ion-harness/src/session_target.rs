use std::path::PathBuf;

/// A listed journal and the revision the caller selected. Recheck under the writer lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTarget {
    /// Use the same canonical parent as `SessionClient::history_path` for an open journal.
    pub path: PathBuf,
    pub id: ion_session::SessionId,
    pub rev: ion_session::Seq,
    pub digest: [u8; 32],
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
        let uuid = uuid::Uuid::parse_str(id).ok()?;
        (id.len() == 36
            && uuid.get_version_num() == 7
            && uuid.get_variant() == uuid::Variant::RFC4122)
            .then_some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_timed_session_and_fork_ids_have_creation_keys() {
        let id = uuid::Uuid::now_v7().to_string();
        let mut target = SessionTarget {
            path: PathBuf::new(),
            id: ion_session::SessionId(id.clone()),
            rev: ion_session::Seq(0),
            digest: [0; 32],
            named: false,
            workspace: None,
        };
        assert_eq!(target.creation_key(), Some(id.as_str()));
        target.id.0 = format!("fork-{id}");
        assert_eq!(target.creation_key(), Some(id.as_str()));
        for invalid in [
            "xxxxxxxx-xxxx-7xxx-8xxx-xxxxxxxxxxxx",
            "00000000-0000-4000-8000-000000000000",
            "fork-00000000-0000-7000-0000-000000000000",
        ] {
            target.id.0 = invalid.into();
            assert_eq!(target.creation_key(), None);
        }
    }
}
