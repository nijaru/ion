//! Verified regular-file reads and coordinated native file replacement.
use std::{
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{self, Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::fs::{Mode, OFlags, open};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
#[error("file published, but syncing its directory failed: {0}")]
pub(crate) struct PublicationSyncError(io::Error);

/// Serializes cooperating Ion mutations, not external editors or shell writes.
/// A fresh parent-directory descriptor survives target-inode replacement and
/// coordinates separate instances/processes without leaving lock files behind.
pub(crate) struct FileMutation<'a> {
    target: PathBuf,
    parent: File,
    stop: Option<&'a CancellationToken>,
}

impl<'a> FileMutation<'a> {
    pub(crate) fn open(
        path: &Path,
        create_parents: bool,
        stop: &'a CancellationToken,
    ) -> io::Result<Self> {
        Self::acquire(path, create_parents, Some(stop))
    }

    /// Presentation saves must not block the control loop behind another writer.
    pub(crate) fn try_open(path: &Path) -> io::Result<Self> {
        Self::acquire(path, false, None)
    }

    fn acquire(
        path: &Path,
        create_parents: bool,
        stop: Option<&'a CancellationToken>,
    ) -> io::Result<Self> {
        check_before_publish(stop)?;
        let target = match fs::symlink_metadata(path) {
            Ok(_) => fs::canonicalize(path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A missing leaf is creatable; a dangling symlink above takes
                // the canonicalization error instead of replacing the link.
                if path.as_os_str().as_bytes().ends_with(b"/") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "file path ends in a directory separator",
                    ));
                }
                let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
                let leaf = path
                    .file_name()
                    .ok_or_else(|| io::Error::other("no file name"))?;
                if create_parents {
                    fs::create_dir_all(parent)?;
                }
                fs::canonicalize(parent)?.join(leaf)
            }
            Err(error) => return Err(error),
        };
        let parent = File::open(
            target
                .parent()
                .ok_or_else(|| io::Error::other("no parent"))?,
        )?;
        if !parent.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file parent is not a directory",
            ));
        }
        loop {
            // Parent creation above can itself be an observed effect. Stop
            // prevents target mutation, not a claim of filesystem rollback.
            check_before_publish(stop)?;
            match parent.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if stop.is_some() => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "configuration writer is busy; retry the save",
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        check_before_publish(stop)?;
        Ok(Self {
            target,
            parent,
            stop,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.target
    }

    pub(crate) fn ensure_writable(&self) -> io::Result<()> {
        // Atomic rename must not bypass the target's effective write access.
        let file = File::from(open(
            &self.target,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(())
    }

    pub(crate) fn create(&self, content: &[u8]) -> io::Result<()> {
        self.publish(content, None, publish_new)
    }

    pub(crate) fn replace(
        &self,
        content: &[u8],
        permissions: Option<Permissions>,
    ) -> io::Result<()> {
        self.publish(content, permissions, |from, to| fs::rename(from, to))
    }

    fn publish(
        &self,
        content: &[u8],
        permissions: Option<Permissions>,
        publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        check_before_publish(self.stop)?;
        let temporary = self
            .target
            .parent()
            .expect("validated parent")
            .join(format!(
                ".ion-{}-{}.tmp",
                std::process::id(),
                uuid::Uuid::now_v7()
            ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| {
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.write_all(content)?;
            file.sync_all()?;
            #[cfg(test)]
            publish_test_hook::run(&self.target);
            check_before_publish(self.stop)?;
            publish(&temporary, &self.target)?;
            // Once published, finish durability even if stop arrives: report
            // the actual effect rather than implying it was cancelled away.
            self.parent
                .sync_all()
                .map_err(|error| io::Error::new(error.kind(), PublicationSyncError(error)))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "linux",
    target_os = "redox"
))]
fn publish_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    // Only the atomic publish can establish that this was a creation.
    // Do not fall back to an overwriting rename, even on filesystems that
    // cannot implement NOREPLACE.
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "linux",
    target_os = "redox"
)))]
fn publish_new(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic create-only file publication is unavailable on this host",
    ))
}

#[cfg(test)]
pub(crate) mod publish_test_hook {
    use super::*;
    use std::sync::Mutex;

    type Hook = (PathBuf, Box<dyn FnOnce() + Send>);
    static HOOK: Mutex<Option<Hook>> = Mutex::new(None);

    pub(crate) fn set(target: PathBuf, action: impl FnOnce() + Send + 'static) {
        let old = HOOK.lock().unwrap().replace((target, Box::new(action)));
        assert!(old.is_none(), "publication test hook already set");
    }

    pub(super) fn run(target: &Path) {
        let action = {
            let mut hook = HOOK.lock().unwrap();
            if hook.as_ref().is_some_and(|(path, _)| path == target) {
                hook.take().map(|(_, action)| action)
            } else {
                None
            }
        };
        if let Some(action) = action {
            action();
        }
    }
}

fn check_before_publish(stop: Option<&CancellationToken>) -> io::Result<()> {
    if stop.is_some_and(CancellationToken::is_cancelled) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cancelled before file publication",
        ));
    }
    Ok(())
}

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    // Checking the path before a blocking open races with replacement. Open
    // nonblocking, then validate the same descriptor we will actually read.
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Read at most `limit` bytes from a verified regular file or its symlink.
/// Special files are rejected without a blocking open; oversized data is an error.
pub fn read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    read_bounded_file(open_regular(path)?, limit)
}

pub(crate) fn read_bounded_file(file: File, limit: usize) -> io::Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let bound = u64::try_from(limit)
        .ok()
        .and_then(|limit| limit.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read byte bound overflow"))?;
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {limit}-byte read bound"),
        )
    };
    if metadata.len() >= bound {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(bound).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn stop_after_lock_acquisition_prevents_publication() {
        let root = std::env::temp_dir().join(format!("ion-publish-stop-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let target = root.join("file.txt");
        fs::write(&target, "old").unwrap();
        let stop = CancellationToken::new();
        let mutation = FileMutation::open(&target, false, &stop).unwrap();
        stop.cancel();
        let result = mutation.replace(b"new", None);
        let bytes = fs::read(&target).unwrap();
        let entries = fs::read_dir(&root).unwrap().count();
        drop(mutation);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(bytes, b"old");
        assert_eq!(entries, 1);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn directory_sync_failure_reports_the_already_published_effect() {
        let root = std::env::temp_dir().join(format!("ion-publish-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let target = root.join("settings.json");
        fs::write(&target, "old").unwrap();
        let mut mutation = FileMutation::try_open(&target).unwrap();
        // Fault the sync boundary with a non-syncable descriptor. The target
        // path and rename are real; no production fault switch is needed.
        mutation.parent = File::open("/dev/null").unwrap();
        let error = mutation.replace(b"new", None).unwrap_err();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(error.get_ref().unwrap().is::<PublicationSyncError>());
        assert!(error.to_string().contains("file published"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_reads_follow_regular_symlinks_and_reject_special_files() {
        let root = std::env::temp_dir().join(format!("ion-file-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("text"), "abc").unwrap();
        symlink("text", root.join("link")).unwrap();
        assert_eq!(read_bounded(&root.join("link"), 3).unwrap(), b"abc");
        assert!(read_bounded(&root.join("text"), 2).is_err());
        assert!(open_regular(&root).is_err());
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("pipe"))
                .status()
                .unwrap()
                .success()
        );
        assert!(open_regular(&root.join("pipe")).is_err());
        symlink("pipe", root.join("pipe-link")).unwrap();
        assert!(read_bounded(&root.join("pipe-link"), 1024).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
