//! Verified regular-file reads and coordinated native file replacement.
use std::{
    ffi::OsStr,
    fs::{self, File, Permissions, TryLockError},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::fs::{AtFlags, Mode, OFlags, open, openat, renameat, unlinkat};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
#[error("file published, but syncing its directory failed: {0}")]
pub(crate) struct PublicationSyncError(io::Error);

/// All file I/O for a mutation uses its locked directory, not a new lookup
/// of the directory's path. The lock only coordinates other Ion writers.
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
        let parent = File::from(open(
            target
                .parent()
                .ok_or_else(|| io::Error::other("no parent"))?,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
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
        let mutation = Self {
            target,
            parent,
            stop,
        };
        mutation.check_parent()?;
        Ok(mutation)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.target
    }

    fn leaf(&self) -> &OsStr {
        self.target.file_name().expect("validated target name")
    }

    fn check_parent(&self) -> io::Result<()> {
        let held = self.parent.metadata()?;
        let path = self.target.parent().expect("validated parent");
        match fs::symlink_metadata(path) {
            Ok(named)
                if named.is_dir() && (named.dev(), named.ino()) == (held.dev(), held.ino()) =>
            {
                Ok(())
            }
            Ok(_) => Err(io::Error::other("file parent directory changed")),
            Err(error) => Err(error),
        }
    }

    fn open_leaf(&self, access: OFlags) -> io::Result<File> {
        // Follow stable symlinks during initial path resolution, not a new
        // symlink installed in the canonical leaf after locking the directory.
        Ok(File::from(openat(
            &self.parent,
            self.leaf(),
            access | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?))
    }

    pub(crate) fn read_bounded(&self, limit: usize) -> io::Result<Vec<u8>> {
        read_bounded_file(self.open_leaf(OFlags::RDONLY)?, limit)
    }

    pub(crate) fn replacement_permissions(&self) -> io::Result<Permissions> {
        // Atomic rename must not bypass the target's effective write access.
        let metadata = self.open_leaf(OFlags::WRONLY)?.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(metadata.permissions())
    }

    pub(crate) fn create(
        &self,
        content: &[u8],
        permissions: Option<Permissions>,
    ) -> io::Result<()> {
        self.publish(content, permissions, true, File::sync_all)
    }

    pub(crate) fn replace(
        &self,
        content: &[u8],
        permissions: Option<Permissions>,
    ) -> io::Result<()> {
        self.publish(content, permissions, false, File::sync_all)
    }

    fn publish(
        &self,
        content: &[u8],
        permissions: Option<Permissions>,
        create_only: bool,
        sync_parent: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        check_before_publish(self.stop)?;
        self.check_parent()?;
        let temporary = format!(".ion-{}-{}.tmp", std::process::id(), uuid::Uuid::now_v7());
        let mut file = File::from(openat(
            &self.parent,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
        )?);
        let staged = (|| {
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.write_all(content)?;
            file.sync_all()?;
            #[cfg(test)]
            publish_test_hook::run(&self.target);
            self.check_parent()?;
            check_before_publish(self.stop)?;
            if create_only {
                publish_new(&self.parent, temporary.as_str(), self.leaf())
            } else {
                Ok(renameat(
                    &self.parent,
                    temporary.as_str(),
                    &self.parent,
                    self.leaf(),
                )?)
            }
        })();
        if staged.is_err() {
            let _ = unlinkat(&self.parent, temporary.as_str(), AtFlags::empty());
            return staged;
        }
        // Once published, finish durability even if stop arrives. Neither a
        // moved path nor a failed directory sync means the rename was undone.
        sync_parent(&self.parent)
            .map_err(|error| io::Error::new(error.kind(), PublicationSyncError(error)))?;
        self.check_parent().map_err(|error| {
            io::Error::other(format!("file published in the original directory, but its path could not be confirmed: {error}"))
        })
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "linux",
    target_os = "redox"
))]
fn publish_new(parent: &File, from: &str, to: &OsStr) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};

    // Only the atomic publish can establish that this was a creation.
    // Do not fall back to an overwriting rename, even on filesystems that
    // cannot implement NOREPLACE.
    Ok(renameat_with(
        parent,
        from,
        parent,
        to,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "linux",
    target_os = "redox"
)))]
fn publish_new(_parent: &File, _from: &str, _to: &OsStr) -> io::Result<()> {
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
    static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

    pub(crate) fn set(target: PathBuf, action: impl FnOnce() + Send + 'static) {
        let mut hooks = HOOKS.lock().unwrap();
        assert!(hooks.iter().all(|(path, _)| *path != target));
        hooks.push((target, Box::new(action)));
    }

    pub(super) fn run(target: &Path) {
        let action = {
            let mut hooks = HOOKS.lock().unwrap();
            hooks
                .iter()
                .position(|(path, _)| path == target)
                .map(|index| hooks.swap_remove(index).1)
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
        let mutation = FileMutation::try_open(&target).unwrap();
        // Keep the real directory for staging and publication; only sync fails.
        let error = mutation
            .publish(b"new", None, false, |_| File::open("/dev/null")?.sync_all())
            .unwrap_err();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(error.get_ref().unwrap().is::<PublicationSyncError>());
        assert!(error.to_string().contains("file published"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn moved_parent_is_not_retargeted_before_or_after_publish() {
        for after in [false, true] {
            let root =
                std::env::temp_dir().join(format!("ion-moved-parent-{}", uuid::Uuid::now_v7()));
            let parent = root.join("current");
            let moved = root.join("original");
            fs::create_dir_all(&parent).unwrap();
            let target = parent.join("file");
            fs::write(&target, "before").unwrap();
            let mutation = FileMutation::try_open(&target).unwrap();
            let swap = {
                let (parent, moved) = (parent.clone(), moved.clone());
                move || {
                    fs::rename(&parent, &moved).unwrap();
                    fs::create_dir(&parent).unwrap();
                    fs::write(parent.join("file"), "another directory").unwrap();
                }
            };
            let error = if after {
                mutation.publish(b"after", None, false, |_| {
                    swap();
                    assert_eq!(mutation.read_bounded(32).unwrap(), b"after");
                    mutation.parent.sync_all()
                })
            } else {
                publish_test_hook::set(mutation.path().to_owned(), swap);
                mutation.replace(b"after", None)
            }
            .unwrap_err();
            assert_eq!(fs::read(&target).unwrap(), b"another directory");
            let expected = if after { "after" } else { "before" };
            assert_eq!(fs::read(moved.join("file")).unwrap(), expected.as_bytes());
            assert_eq!(
                fs::read_dir(&moved).unwrap().count(),
                1,
                "staged file leaked after move"
            );
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
            assert_eq!(
                error.to_string().contains("file published"),
                after,
                "{error}"
            );
            assert!(error.to_string().contains("parent directory changed"));
            fs::remove_dir_all(root).unwrap();
        }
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
