use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::Command,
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
    repo: PathBuf,
    path: PathBuf,
    branch: String,
    head: String,
}

impl Worktree {
    /// Create a worktree of `repo` under `parent` on a fresh `ion/wt-*` branch.
    pub fn create(repo: &Path, parent: &Path) -> Result<Self, WorktreeError> {
        let head = git("rev-parse", repo, [os("rev-parse"), os("HEAD")])?;
        let head = head.trim().to_owned();
        let tag = &Uuid::new_v4().simple().to_string()[..12];
        let branch = format!("ion/wt-{tag}");
        let path = parent.join(format!("ion-wt-{tag}"));
        ion_core::sqlite::create_private_dir_all(parent)?;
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
        )?;
        Ok(Self {
            repo: repo.to_owned(),
            path,
            branch,
            head,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Remove the worktree only while it is untouched; otherwise report it.
    pub fn finish(self) -> Cleanup {
        let dirty = match git("status", &self.path, [os("status"), os("--porcelain")]) {
            Ok(out) => !out.trim().is_empty(),
            Err(err) => return self.kept(err.to_string()),
        };
        if dirty {
            return self.kept("uncommitted changes".into());
        }
        let head = match git("rev-parse", &self.path, [os("rev-parse"), os("HEAD")]) {
            Ok(head) => head.trim().to_owned(),
            Err(err) => return self.kept(err.to_string()),
        };
        if head != self.head {
            return self.kept("new commits".into());
        }
        if let Err(err) = git(
            "worktree remove",
            &self.repo,
            [os("worktree"), os("remove"), os(&self.path)],
        ) {
            return self.kept(err.to_string());
        }
        let _ = git(
            "branch delete",
            &self.repo,
            [os("branch"), os("-D"), os("-q"), os(&self.branch)],
        );
        Cleanup::Removed
    }

    fn kept(self, reason: String) -> Cleanup {
        Cleanup::Kept {
            path: self.path,
            reason,
        }
    }
}

pub enum Cleanup {
    /// The worktree was untouched since launch and has been removed.
    Removed,
    /// The worktree holds user-visible work and was left in place.
    Kept { path: PathBuf, reason: String },
}

fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_owned()
}

fn git(
    op: &'static str,
    dir: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<String, WorktreeError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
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
    fn clean_worktree_is_removed_and_branch_pruned() {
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
        assert!(matches!(wt.finish(), Cleanup::Removed));
        assert!(!path.exists());
        assert!(
            git("test branches", &repo, ["branch", "--list", "ion/wt-*"])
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
        match wt.finish() {
            Cleanup::Kept { path: kept, reason } => {
                assert_eq!(kept, path);
                assert!(reason.contains("uncommitted"), "{reason}");
                assert!(path.join("scratch.txt").is_file());
            }
            Cleanup::Removed => panic!("dirty worktree removed"),
        }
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
        match wt.finish() {
            Cleanup::Kept { path: kept, reason } => {
                assert_eq!(kept, path);
                assert!(reason.contains("new commits"), "{reason}");
            }
            Cleanup::Removed => panic!("committed worktree removed"),
        }
    }
}
