//! Checked physical identity of a workspace used during binding and MCP launch.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl WorkspaceIdentity {
    pub(crate) fn capture(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot resolve working directory {}", path.display()))?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(metadata.is_dir(), "working directory is not a directory");
        Ok(Self {
            path,
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            Self::capture(&self.path)? == *self,
            "working directory changed during preparation: {}",
            self.path.display()
        );
        Ok(())
    }
}
