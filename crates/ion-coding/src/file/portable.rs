use std::{
    fs::{self, File, Metadata},
    io,
    path::{Path, PathBuf},
};

use ion_runtime::{CancellationToken, ToolError};
use tempfile::NamedTempFile;

use super::{check_cancel, write_stage};

pub(crate) struct Target {
    path: PathBuf,
}

impl Target {
    pub fn new(
        path: &Path,
        create_dirs: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        check_cancel(cancel)?;
        let parent = path
            .parent()
            .ok_or_else(|| ToolError::InvalidArgs("path has no parent".into()))?;
        let name = path
            .file_name()
            .ok_or_else(|| ToolError::InvalidArgs("path has no filename".into()))?;
        if create_dirs {
            fs::create_dir_all(parent)?;
        }
        let parent = parent.canonicalize()?;
        Ok(Self {
            path: parent.join(name),
        })
    }

    pub fn metadata(&self) -> Result<Option<Metadata>, ToolError> {
        match self.path.symlink_metadata() {
            Ok(meta) if meta.is_file() => Ok(Some(meta)),
            Ok(meta) if meta.is_symlink() && !self.path.try_exists()? => Ok(None),
            Ok(_) => Err(ToolError::Failed("target must be a regular file".into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub(super) fn open(&self) -> Result<Option<File>, ToolError> {
        self.metadata()?
            .map(|_| super::open_regular(&self.path))
            .transpose()
    }

    pub fn publish(
        &self,
        bytes: &[u8],
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| ToolError::InvalidArgs("path has no parent".into()))?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        write_stage(tmp.as_file_mut(), bytes, cancel)?;
        if let Some(meta) = self.metadata()? {
            tmp.as_file()
                .set_permissions(super::replacement_permissions(&meta)?)?;
        }
        tmp.as_file().sync_all()?;
        self.verify_base(base, cancel)?;
        check_cancel(cancel)?;
        tmp.persist(&self.path).map_err(|err| err.error)?;
        Ok(())
    }
}
