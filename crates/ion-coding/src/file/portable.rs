use std::{
    fs::{self, File, Metadata, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use ion_runtime::CancellationToken;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use ion_runtime::ToolError;

use super::{EDIT_LIMIT, SCAN_LIMIT, check_cancel, chunks};

pub(crate) struct Target {
    path: PathBuf,
    _parent: File,
}

impl Target {
    pub fn lock(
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
        let dir = File::open(&parent)?;
        loop {
            check_cancel(cancel)?;
            match dir.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        Ok(Self {
            path: parent.join(name),
            _parent: dir,
        })
    }

    pub fn metadata(&self) -> Result<Option<Metadata>, ToolError> {
        match self.path.symlink_metadata() {
            Ok(meta) if meta.is_file() => Ok(Some(meta)),
            Ok(_) => Err(ToolError::Failed("target must be a regular file".into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn read(&self, cancel: &CancellationToken) -> Result<Vec<u8>, ToolError> {
        if self.metadata()?.is_none() {
            return Err(ToolError::Failed("target does not exist".into()));
        }
        let mut out = Vec::new();
        chunks(&mut File::open(&self.path)?, EDIT_LIMIT, cancel, |buf| {
            out.extend_from_slice(buf)
        })?;
        Ok(out)
    }

    pub fn publish(
        &self,
        bytes: &[u8],
        no_replace: bool,
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| ToolError::InvalidArgs("path has no parent".into()))?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        for buf in bytes.chunks(64 * 1024) {
            check_cancel(cancel)?;
            tmp.write_all(buf)?;
        }
        if !no_replace && let Some(meta) = self.metadata()? {
            tmp.as_file().set_permissions(meta.permissions())?;
        }
        tmp.as_file().sync_all()?;
        if let Some(base) = base {
            if self.metadata()?.is_none() {
                return Err(ToolError::Failed(
                    "base digest requires an existing target".into(),
                ));
            }
            let mut hash = Sha256::new();
            chunks(&mut File::open(&self.path)?, SCAN_LIMIT, cancel, |buf| {
                hash.update(buf)
            })?;
            if !base.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())) {
                return Err(ToolError::Failed("base digest mismatch".into()));
            }
        }
        check_cancel(cancel)?;
        if no_replace {
            tmp.persist_noclobber(&self.path).map_err(|err| err.error)?;
        } else {
            tmp.persist(&self.path).map_err(|err| err.error)?;
        }
        Ok(())
    }
}
