use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use ion_runtime::CancellationToken;
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, renameat},
    sys::stat::Mode,
    unistd::{UnlinkatFlags, linkat, unlinkat},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use ion_runtime::ToolError;

use super::{check_cancel, chunks, regular};

pub(crate) struct Target {
    name: OsString,
    dir: File,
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
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NONBLOCK)
            .open(parent)?;
        loop {
            check_cancel(cancel)?;
            match dir.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        Ok(Self {
            name: name.into(),
            dir,
        })
    }

    fn open(&self) -> Result<Option<File>, ToolError> {
        match openat(
            &self.dir,
            self.name.as_os_str(),
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(regular(File::from(fd))?)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(io::Error::from(err).into()),
        }
    }

    pub fn read(&self, cancel: &CancellationToken) -> Result<Vec<u8>, ToolError> {
        let file = self
            .open()?
            .ok_or_else(|| ToolError::Failed("target does not exist".into()))?;
        let mut out = Vec::new();
        chunks(file, cancel, |buf| out.extend_from_slice(buf))?;
        Ok(out)
    }

    pub fn publish(
        &self,
        bytes: &[u8],
        no_replace: bool,
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let mut tmp = Stage::new(&self.dir)?;
        for buf in bytes.chunks(64 * 1024) {
            check_cancel(cancel)?;
            tmp.file.write_all(buf)?;
        }
        let old = if no_replace { None } else { self.open()? };
        if let Some(file) = &old {
            tmp.file.set_permissions(file.metadata()?.permissions())?;
        }
        tmp.file.sync_all()?;
        if let Some(base) = base {
            let file = self.open()?.ok_or_else(|| {
                ToolError::Failed("base digest requires an existing target".into())
            })?;
            let mut hash = Sha256::new();
            chunks(file, cancel, |buf| hash.update(buf))?;
            if !base.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())) {
                return Err(ToolError::Failed("base digest mismatch".into()));
            }
        }
        check_cancel(cancel)?;
        let name = self.name.as_os_str();
        if no_replace {
            linkat(
                &self.dir,
                tmp.name.as_str(),
                &self.dir,
                name,
                AtFlags::empty(),
            )
            .map_err(io::Error::from)?;
        } else {
            renameat(&self.dir, tmp.name.as_str(), &self.dir, name).map_err(io::Error::from)?;
            tmp.name.clear();
        }
        Ok(())
    }
}

struct Stage<'a> {
    dir: &'a File,
    name: String,
    file: File,
}

impl<'a> Stage<'a> {
    fn new(dir: &'a File) -> io::Result<Self> {
        let name = format!(".ion-{}", Uuid::now_v7());
        let fd = openat(
            dir,
            name.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;
        Ok(Self {
            dir,
            name,
            file: fd.into(),
        })
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let _ = unlinkat(self.dir, self.name.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn publication_stays_with_locked_directory_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("old"), "first").unwrap();
        let cancel = CancellationToken::new();
        let old = Target::lock(&a.join("old"), false, &cancel).unwrap();

        fs::rename(&a, &b).unwrap();
        fs::create_dir(&a).unwrap();
        fs::write(a.join("old"), "other").unwrap();

        assert_eq!(old.read(&cancel).unwrap(), b"first");
        old.publish(b"edited", false, None, &cancel).unwrap();
        assert_eq!(fs::read(a.join("old")).unwrap(), b"other");
        assert_eq!(fs::read(b.join("old")).unwrap(), b"edited");
        let new = Target {
            name: "new".into(),
            dir: old.dir,
        };
        new.publish(b"created", true, None, &cancel).unwrap();
        assert!(!a.join("new").exists());
        assert_eq!(fs::read(b.join("new")).unwrap(), b"created");
        assert_eq!(fs::read_dir(b).unwrap().count(), 2);
    }
}
