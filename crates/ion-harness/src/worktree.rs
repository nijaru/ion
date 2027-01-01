use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("git {op} in {dir}: {msg}")]
    Git {
        op: &'static str,
        dir: PathBuf,
        msg: String,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A managed git worktree created for one Ion session.
#[derive(Debug, Clone)]
pub struct Worktree {
    path: PathBuf,
    cwd: Option<PathBuf>,
    branch: String,
}

impl Worktree {
    /// Create a worktree of `repo` under `parent` on a fresh `ion/wt-*` branch.
    /// Call on a blocking worker, not from an async task.
    pub fn create(repo: &Path, parent: &Path) -> Result<Self, WorktreeError> {
        let prefix = git("rev-parse", repo, ["rev-parse", "--show-prefix"])?;
        let tag = &Uuid::new_v4().simple().to_string()[..12];
        let branch = format!("ion/wt-{tag}");
        ion_session::sqlite::create_private_dir_all(parent)?;
        // Git resolves relative arguments after -C, unlike the caller opening the workspace.
        let path = parent.canonicalize()?.join(format!("ion-wt-{tag}"));
        git(
            "worktree add",
            repo,
            [
                os("worktree"),
                os("add"),
                os("-q"),
                os("-b"),
                os(&branch),
                os(&path),
                os("HEAD"),
            ],
        )
        .map_err(|mut err| {
            // A checkout hook can fail after Git has registered the tree and written files.
            if let WorktreeError::Git { msg, .. } = &mut err {
                msg.push_str(&format!(
                    "; check worktree {} and branch {branch}",
                    path.display()
                ));
            }
            err
        })?;
        // An untracked package may be absent or a symlink in HEAD.
        let cwd = path
            .join(prefix.trim_end_matches('\n'))
            .canonicalize()
            .ok()
            .filter(|dir| dir.starts_with(&path) && dir.is_dir());
        Ok(Self { path, cwd, branch })
    }

    pub fn cwd(&self) -> &Path {
        self.cwd.as_deref().unwrap_or(&self.path)
    }

    /// The original directory was not usable inside the new checkout.
    pub fn cwd_fell_back(&self) -> bool {
        self.cwd.is_none()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }
}

fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_owned()
}

fn git(
    op: &'static str,
    dir: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<String, WorktreeError> {
    let mut git = Command::new("git");
    // Fixture commits and checkouts must not use a contributor's signer or hooks.
    #[cfg(test)]
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            dir.join(".git/ion-empty-global-config"),
        )
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    git.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = ion_agent::process::launch_blocking(|| git.spawn())
        .and_then(std::process::Child::wait_with_output)
        .map_err(|err| WorktreeError::Git {
            op,
            dir: dir.to_owned(),
            msg: err.to_string(),
        })?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(WorktreeError::Git {
            op,
            dir: dir.to_owned(),
            msg,
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;

    use super::*;

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("canary.txt"), "keep").unwrap();
        git("test init", &repo, ["init", "-q"]).unwrap();
        fs::write(repo.join("seed.txt"), "seed").unwrap();
        git("test add", &repo, ["add", "."]).unwrap();
        git(
            "test commit",
            &repo,
            [
                "-c",
                "user.name=ion",
                "-c",
                "user.email=ion@local",
                "commit",
                "-qm",
                "init",
            ],
        )
        .unwrap();
        (dir, repo)
    }

    #[test]
    fn clean_worktree_is_preserved() {
        let (dir, repo) = repo();
        let parent = dir.path().join("parent");
        let wt = Worktree::create(&repo, &parent).unwrap();
        let path = wt.path().to_owned();
        assert!(path.is_dir());
        assert!(path.join("canary.txt").is_file());
        assert_eq!(
            git("test head", &path, ["rev-parse", "--abbrev-ref", "HEAD"])
                .unwrap()
                .trim(),
            wt.branch()
        );
        drop(wt);
        assert!(path.exists());
        assert!(
            !git("test branches", &repo, ["branch", "--list", "ion/wt-*"])
                .unwrap()
                .trim()
                .is_empty()
        );
        assert_eq!(fs::read_to_string(repo.join("canary.txt")).unwrap(), "keep");
    }

    #[test]
    fn dirty_worktree_is_kept() {
        let (dir, repo) = repo();
        let parent = dir.path().join("parent");
        let wt = Worktree::create(&repo, &parent).unwrap();
        fs::write(wt.path().join("scratch.txt"), "user work").unwrap();
        let path = wt.path().to_owned();
        drop(wt);
        assert!(path.join("scratch.txt").is_file());
    }

    #[test]
    fn committed_worktree_is_kept() {
        let (dir, repo) = repo();
        let parent = dir.path().join("parent");
        let wt = Worktree::create(&repo, &parent).unwrap();
        fs::write(wt.path().join("work.txt"), "committed").unwrap();
        git("test add", wt.path(), ["add", "."]).unwrap();
        git(
            "test commit",
            wt.path(),
            [
                "-c",
                "user.name=ion",
                "-c",
                "user.email=ion@local",
                "commit",
                "-qm",
                "work",
            ],
        )
        .unwrap();
        let path = wt.path().to_owned();
        drop(wt);
        assert!(path.join("work.txt").is_file());
    }
}
