use super::{ModelMeta, TuiHost};
use ion_agent::{SessionClient, SessionSettings};
use std::{fs::File, io::Read, path::Path};

#[derive(Default)]
pub(super) struct Snapshot {
    pub settings: Option<SessionSettings>,
    pub meta: ModelMeta,
    pub dir: String,
    pub name: Option<String>,
    pub refresh: bool,
    pub ephemeral: bool,
    pub resume_disabled: Option<String>,
    pub access: Option<ion_harness::Access>,
}

impl Snapshot {
    pub fn peer(&self) -> Option<&str> {
        self.settings
            .as_ref()
            .filter(|s| s.peer_id.is_some())
            .map(|s| s.model.provider.0.as_str())
    }

    pub async fn read(
        session: &SessionClient,
        host: &impl TuiHost,
    ) -> Result<Self, ion_agent::RuntimeError> {
        let settings = session.settings().await?;
        let meta = host.model_meta(&settings.model);
        let mut snapshot = Self {
            settings: Some(settings),
            meta,
            name: session.name().await?,
            refresh: true,
            ephemeral: session.history_path().is_none(),
            resume_disabled: host.require_saved_sessions().err(),
            access: host.execution_access(),
            ..Self::default()
        };
        snapshot.set_branch(None);
        Ok(snapshot)
    }

    pub fn set_branch(&mut self, branch: Option<String>) {
        if let Some(s) = &self.settings {
            self.dir = super::footer::workspace(&s.cwd, branch);
        }
    }
}

pub(super) fn branch(cwd: &Path) -> Option<String> {
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        let Ok(meta) = git.metadata() else { continue };
        let head = if meta.is_dir() {
            git.join("HEAD")
        } else {
            let link = git_text(&git)?;
            dir.join(link.trim().strip_prefix("gitdir: ")?).join("HEAD")
        };
        let text = git_text(&head)?;
        let text = text.trim();
        return if let Some(name) = text
            .strip_prefix("ref: refs/heads/")
            .filter(|s| !s.is_empty())
        {
            Some(name.into())
        } else if matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(text[..7].into())
        } else {
            None
        };
    }
    None
}

fn git_text(path: &Path) -> Option<String> {
    const LIMIT: u64 = 8192;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn git_head_handles_ancestors_worktrees_and_detached_heads() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo/src");
        fs::create_dir_all(&cwd).unwrap();
        let git = dir.path().join("repo/.git");
        fs::create_dir(&git).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/feature/status\n").unwrap();
        assert_eq!(branch(&cwd).as_deref(), Some("feature/status"));

        let worktree = dir.path().join("worktree");
        let meta = git.join("worktrees/status");
        fs::create_dir_all(&meta).unwrap();
        fs::create_dir(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../repo/.git/worktrees/status\n",
        )
        .unwrap();
        fs::write(meta.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        assert_eq!(branch(&worktree).as_deref(), Some("topic"));
        fs::write(
            meta.join("HEAD"),
            "abcdef1234567890abcdef1234567890abcdef12\n",
        )
        .unwrap();
        assert_eq!(branch(&worktree).as_deref(), Some("abcdef1"));
        fs::write(meta.join("HEAD"), "ref: invalid\n").unwrap();
        assert_eq!(branch(&worktree), None);
    }
}
