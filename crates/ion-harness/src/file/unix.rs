use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use ion_agent::{CancellationToken, ToolError};
use rustix::{
    fs::{Access, AtFlags, Mode, OFlags, accessat, mkdirat, openat, renameat, statat, unlinkat},
    io::Errno,
};
use uuid::Uuid;

use super::{check_cancel, regular, write_stage};

pub(crate) struct Target {
    name: OsString,
    dir: File,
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
            create_dirs_durable(parent)?;
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NONBLOCK).bits() as i32)
            .open(parent)?;
        Ok(Self {
            name: name.into(),
            dir,
        })
    }

    // Canonicalization chose the queue key before waiting for locks. Walk
    // it again by descriptor so a replaced parent cannot redirect a write.
    pub fn scoped(
        root: &Path,
        path: &Path,
        create_dirs: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        use std::path::Component;

        let denied = || ToolError::Denied("invalid workspace write target".into());
        let relative = path.strip_prefix(root).map_err(|_| denied())?;
        let name = relative.file_name().ok_or_else(denied)?;
        let mut dir = File::open("/")?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for (part, create) in root
            .strip_prefix("/")
            .map_err(|_| denied())?
            .components()
            .map(|c| (c, false))
            .chain(
                relative
                    .parent()
                    .ok_or_else(denied)?
                    .components()
                    .map(|c| (c, create_dirs)),
            )
        {
            check_cancel(cancel)?;
            let Component::Normal(name) = part else {
                return Err(denied());
            };
            let open = || openat(&dir, name, flags, Mode::empty());
            let fd = match open() {
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, name, Mode::from_bits_truncate(0o777)) {
                        Ok(()) => dir.sync_all()?,
                        Err(Errno::EXIST) => {}
                        Err(err) => return Err(io::Error::from(err).into()),
                    }
                    open()
                }
                result => result,
            }
            .map_err(io::Error::from)?;
            dir = File::from(fd);
        }
        Ok(Self {
            dir,
            name: name.into(),
        })
    }

    pub(super) fn open(&self) -> Result<Option<File>, ToolError> {
        match openat(
            &self.dir,
            self.name.as_os_str(),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(regular(File::from(fd))?)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP)
                if matches!(
                    statat(&self.dir, self.name.as_os_str(), AtFlags::empty()),
                    Err(Errno::NOENT)
                ) =>
            {
                Ok(None)
            }
            Err(err) => Err(io::Error::from(err).into()),
        }
    }

    pub(super) fn permissions(&self) -> Result<Option<fs::Permissions>, ToolError> {
        self.open()?
            .map(|file| {
                // renameat checks the directory, not whether we can write the target.
                let permissions = super::replacement_permissions(&file.metadata()?)?;
                accessat(
                    &self.dir,
                    self.name.as_os_str(),
                    Access::WRITE_OK,
                    AtFlags::empty(),
                )
                .map_err(io::Error::from)?;
                Ok(permissions)
            })
            .transpose()
    }

    pub fn stage(&self, bytes: &[u8], cancel: &CancellationToken) -> Result<Staged<'_>, ToolError> {
        let mut tmp = Stage::new(&self.dir)?;
        write_stage(&mut tmp.file, bytes, cancel)?;
        let permissions = self.permissions()?;
        if let Some(mode) = &permissions {
            tmp.file.set_permissions(mode.clone())?;
        }
        tmp.file.sync_all()?;
        Ok(Staged {
            target: self,
            tmp,
            permissions,
        })
    }
}

pub(crate) struct Staged<'a> {
    pub(super) target: &'a Target,
    tmp: Stage<'a>,
    pub(super) permissions: Option<fs::Permissions>,
}

impl Staged<'_> {
    pub fn publish(
        mut self,
        base: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        // Lock the pinned parent inode, not the file we're about to replace.
        // A separate open (not dup) releases the lock on drop, including on
        // errors. Never hold two directory locks during a multi-file edit.
        let dir = openat(
            &self.target.dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let guard = super::lock_publication(dir.into(), cancel)?;
        self.verify(base, cancel)?;
        check_cancel(cancel)?;
        renameat(
            &self.target.dir,
            self.tmp.name.as_str(),
            &self.target.dir,
            self.target.name.as_os_str(),
        )
        .map_err(io::Error::from)?;
        self.tmp.name.clear();
        drop(guard);
        self.target
            .dir
            .sync_all()
            .map_err(|err| ToolError::Cleanup(err.to_string()))
    }
}

fn create_dirs_durable(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut dir = path;
    while !dir.try_exists()? {
        missing.push(dir);
        dir = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
    }
    for child in missing.into_iter().rev() {
        match fs::create_dir(child) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && child.is_dir() => {}
            Err(err) => return Err(err),
        }
        File::open(child)?.sync_all()?;
        File::open(dir)?.sync_all()?;
        dir = child;
    }
    Ok(())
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
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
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
            let _ = unlinkat(self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn publication_respects_permissions_changed_after_staging() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let digest = format!("{:x}", Sha256::digest(b"old"));
        for base in [None, Some(digest.as_str())] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let cancel = CancellationToken::new();
            let target = Target::new(&path, false, &cancel).unwrap();
            let staged = target.stage(b"new", &cancel).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
            let err = staged.publish(base, &cancel).unwrap_err();
            assert!(err.to_string().contains("read-only"));
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert!(fs::metadata(&path).unwrap().permissions().readonly());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn preflight_rejects_a_writable_mode_change_or_new_destination() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let cancel = CancellationToken::new();
        let target = Target::new(&path, false, &cancel).unwrap();
        let create = target.stage(b"new", &cancel).unwrap();
        fs::write(&path, b"external").unwrap();
        assert!(create.verify(None, &cancel).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let replace = target.stage(b"new", &cancel).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(replace.verify(None, &cancel).is_err());
        assert!(replace.publish(None, &cancel).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"external");
    }

    #[test]
    fn competing_processes_cannot_publish_the_same_base_twice() {
        use sha2::{Digest, Sha256};
        use std::process::Command;

        // Give both processes enough data to overlap digest scans without the lock.
        let original = vec![b'x'; 1024 * 1024];
        const CHILD: &str = "ION_TEST_DIGEST_WRITER";
        if let Some(path) = std::env::var_os(CHILD) {
            let cancel = CancellationToken::new();
            let target = Target::new(Path::new(&path), false, &cancel).unwrap();
            let stage = target.stage(b"child", &cancel).unwrap();
            let digest = format!("{:x}", Sha256::digest(&original));
            // Both stages are ready before the parent releases the barrier.
            println!("ready");
            std::io::stdin().read_line(&mut String::new()).unwrap();
            match stage.publish(Some(&digest), &cancel) {
                Ok(()) => println!("published"),
                Err(ToolError::Failed(msg)) if msg == "base digest mismatch" => println!("stale"),
                result => panic!("unexpected publication: {result:?}"),
            }
            return;
        }
        use std::{
            io::{BufRead, BufReader},
            process::Stdio,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        fs::write(&path, original).unwrap();
        let mut children = [(); 2].map(|_| {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "file::unix::tests::competing_processes_cannot_publish_the_same_base_twice",
                    "--nocapture",
                ])
                .env(CHILD, &path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(lines.any(|line| line.unwrap().ends_with("ready")));
            (child, lines)
        });
        for (child, _) in &mut children {
            drop(child.stdin.take());
        }
        let mut results = children.map(|(mut child, mut lines)| {
            let result = lines.next().unwrap().unwrap();
            assert!(child.wait().unwrap().success());
            result
        });
        results.sort();
        assert_eq!(results, ["published", "stale"]);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn scoped_target_rejects_a_replaced_parent_after_queue_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("work");
        let parent = root.join("parent");
        fs::create_dir_all(&parent).unwrap();
        let selected = parent.canonicalize().unwrap().join("new/file");
        fs::remove_dir(&parent).unwrap();
        std::os::unix::fs::symlink(&base, parent).unwrap();
        assert!(Target::scoped(&root, &selected, true, &CancellationToken::new()).is_err());
        assert!(!base.join("new").exists());
    }

    #[test]
    fn publication_stays_with_open_directory_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("old"), "first").unwrap();
        let cancel = CancellationToken::new();
        let old = Target::new(&a.join("old"), false, &cancel).unwrap();

        fs::rename(&a, &b).unwrap();
        fs::create_dir(&a).unwrap();
        fs::write(a.join("old"), "other").unwrap();

        assert_eq!(old.read(&cancel).unwrap(), b"first");
        old.publish(b"edited", None, &cancel).unwrap();
        assert_eq!(fs::read(a.join("old")).unwrap(), b"other");
        assert_eq!(fs::read(b.join("old")).unwrap(), b"edited");
        let new = Target {
            name: "new".into(),
            dir: old.dir,
        };
        new.publish(b"created", None, &cancel).unwrap();
        assert!(!a.join("new").exists());
        assert_eq!(fs::read(b.join("new")).unwrap(), b"created");
        assert_eq!(fs::read_dir(b).unwrap().count(), 2);
    }
}
