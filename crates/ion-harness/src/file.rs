mod queue;
mod text;
pub(super) use queue::{mutate, mutate_many, preflight_error};
pub(super) use text::TextCheck;
#[cfg(not(unix))]
mod portable;
#[cfg(unix)]
mod unix;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

use ion_agent::{CancellationToken, ToolError};
use sha2::{Digest, Sha256};

#[cfg(not(unix))]
pub(super) use portable::{Staged, Target};
#[cfg(unix)]
pub(super) use unix::{Staged, Target};

pub(super) fn has_nul(bytes: &[u8]) -> bool {
    memchr::memchr(0, bytes).is_some()
}

pub(super) fn check_text_arg(text: &str) -> Result<(), ToolError> {
    if has_nul(text.as_bytes()) {
        return Err(ToolError::InvalidArgs(
            "text must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

pub(super) fn binary(size: u64) -> ToolError {
    ToolError::Failed(format!(
        "File appears to be binary ({size} bytes), not UTF-8 text"
    ))
}

pub(super) fn open_regular(path: &Path) -> Result<File, ToolError> {
    if !path.metadata()?.is_file() {
        return Err(ToolError::Failed("target must be a regular file".into()));
    }
    regular(open_options(false).read(true).open(path)?)
}

pub(super) fn nofollow() -> OpenOptions {
    open_options(true)
}

fn open_options(nofollow: bool) -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        use rustix::fs::OFlags;
        let mut flags = OFlags::NONBLOCK;
        flags.set(OFlags::NOFOLLOW, nofollow);
        opts.custom_flags(flags.bits() as i32);
    }
    #[cfg(not(unix))]
    let _ = (&mut opts, nofollow);
    opts
}

pub(super) fn read_regular(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    read_options(path, cap, true)
}

pub(super) fn read_following(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    read_options(path, cap, false)
}

fn read_options(path: &Path, cap: u64, nofollow: bool) -> io::Result<Option<Vec<u8>>> {
    let meta = if nofollow {
        path.symlink_metadata()
    } else {
        path.metadata()
    };
    match meta {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let file = match open_options(nofollow).read(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    if meta.len() <= cap {
        file.take(cap + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 <= cap {
            return Ok(Some(buf));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("file exceeds {cap} bytes"),
    ))
}

impl Staged<'_> {
    pub(super) fn verify(
        &self,
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        self.target.verify_base(base, cancel)?;
        // A digest cannot detect chmod while staging the rest of an edit
        // or waiting for the publication lock.
        if self.target.permissions()? != self.permissions {
            return Err(ToolError::Failed(
                "target permissions or existence changed during staging".into(),
            ));
        }
        Ok(())
    }
}

impl Target {
    pub fn publish(
        &self,
        bytes: &[u8],
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        self.stage(bytes, cancel)?.publish(base, cancel)
    }

    pub fn read(&self, cancel: &CancellationToken) -> Result<Vec<u8>, ToolError> {
        let mut file = self
            .open()?
            .ok_or_else(|| ToolError::Failed("target does not exist".into()))?;
        let mut out = Vec::new();
        chunks(&mut file, EDIT_LIMIT, cancel, |buf| {
            out.extend_from_slice(buf)
        })?;
        Ok(out)
    }

    fn verify_base(&self, base: Option<&str>, cancel: &CancellationToken) -> Result<(), ToolError> {
        if let Some(base) = base {
            let mut file = self.open()?.ok_or_else(|| {
                ToolError::Failed("base digest requires an existing target".into())
            })?;
            let before = file.metadata()?;
            let mut hash = Sha256::new();
            chunks(&mut file, SCAN_LIMIT, cancel, |buf| hash.update(buf))?;
            if !base.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())) {
                return Err(ToolError::Failed("base digest mismatch".into()));
            }
            // The open file can be unchanged while the directory entry now
            // names a different inode. External writers can still race rename.
            let current = self
                .open()?
                .ok_or_else(|| ToolError::Failed("target disappeared".into()))?;
            if !same_file(&before, &current.metadata()?)? {
                return Err(ToolError::Failed(
                    "target changed during verification".into(),
                ));
            }
        }
        Ok(())
    }
}

fn lock_publication(lock: File, cancel: &CancellationToken) -> Result<File, ToolError> {
    loop {
        check_cancel(cancel)?;
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Err(fs::TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

fn write_stage(file: &mut File, bytes: &[u8], cancel: &CancellationToken) -> Result<(), ToolError> {
    for buf in bytes.chunks(64 * 1024) {
        check_cancel(cancel)?;
        file.write_all(buf)?;
    }
    Ok(())
}

fn replacement_permissions(meta: &fs::Metadata) -> Result<fs::Permissions, ToolError> {
    let permissions = meta.permissions();
    if permissions.readonly() {
        return Err(ToolError::Failed(
            "Permission denied: target is read-only".into(),
        ));
    }
    Ok(permissions)
}

fn regular(file: File) -> Result<File, ToolError> {
    if !file.metadata()?.is_file() {
        return Err(ToolError::Failed("target must be a regular file".into()));
    }
    Ok(file)
}

pub(super) const PUBLICATION_CAP: usize = 256 * 1024;
pub(super) const EDIT_LIMIT: u64 = 16 * 1024 * 1024;
pub(super) const SCAN_LIMIT: u64 = 64 * 1024 * 1024;

pub(super) fn chunks(
    file: &mut File,
    cap: u64,
    cancel: &CancellationToken,
    mut apply: impl FnMut(&[u8]),
) -> Result<(), ToolError> {
    chunks_until(file, 0, cap, cancel, |chunk| {
        apply(chunk);
        true
    })?;
    Ok(())
}

/// Returns true at EOF, false if the consumer stopped early.
pub(super) fn chunks_until(
    file: &mut File,
    offset: u64,
    cap: u64,
    cancel: &CancellationToken,
    mut apply: impl FnMut(&[u8]) -> bool,
) -> Result<bool, ToolError> {
    let before = file.metadata()?;
    if before.len() > cap {
        return Err(too_large(cap));
    }
    if offset != 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    let mut total = offset;
    let mut buf = vec![0; 64 * 1024];
    let eof = loop {
        check_cancel(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break true;
        }
        total += n as u64;
        if total > cap {
            return Err(too_large(cap));
        }
        if !apply(&buf[..n]) {
            break false;
        }
    };
    if (eof && total != before.len()) || !same_file(&before, &file.metadata()?)? {
        return Err(ToolError::Failed("file changed during read".into()));
    }
    Ok(eof)
}

fn too_large(cap: u64) -> ToolError {
    ToolError::Failed(format!("file exceeds {cap} bytes"))
}

pub(super) fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            a.dev(),
            a.ino(),
            a.mtime(),
            a.mtime_nsec(),
            a.ctime(),
            a.ctime_nsec(),
        ) != (
            b.dev(),
            b.ino(),
            b.mtime(),
            b.mtime_nsec(),
            b.ctime(),
            b.ctime_nsec(),
        ) {
            return Ok(false);
        }
    }
    Ok(a.is_file() && b.is_file() && a.len() == b.len() && a.modified()? == b.modified()?)
}

pub(super) fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_detects_changes_to_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        fs::write(&path, b"before").unwrap();
        let mut file = open_regular(&path).unwrap();
        let update = OpenOptions::new().write(true).open(path).unwrap();
        assert!(
            chunks(&mut file, 1024, &CancellationToken::new(), |_| update
                .set_len(2)
                .unwrap())
            .is_err()
        );
    }
}
