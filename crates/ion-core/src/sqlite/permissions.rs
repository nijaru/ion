#[cfg(unix)]
pub(super) mod unix;

use crate::{JournalError, journal::storage};

use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

fn private_file() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut dir = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    match create_private_dir(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                create_private_dir_all(parent)?;
                match create_private_dir(path) {
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                        Ok(())
                    }
                    res => res,
                }
            } else {
                Err(err)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        res => res,
    }
}

fn db_file() -> OpenOptions {
    let mut opts = private_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts
}

pub(super) enum Open {
    New,
    Existing,
    Either,
}

pub(super) struct Lease {
    path: PathBuf,
    #[cfg(unix)]
    file: unix::Writer,
    #[cfg(not(unix))]
    file: File,
}

impl Lease {
    pub(super) fn open(path: PathBuf, mode: Open) -> Result<(Self, bool), JournalError> {
        #[cfg(unix)]
        let (file, created) = unix::Writer::open(&path, mode)?;
        #[cfg(not(unix))]
        let (file, created) = {
            let mut name = path.as_os_str().to_os_string();
            name.push(".lock");
            let file = private_file()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(name)
                .map_err(storage)?;
            lock(&file)?;
            let (_, created) = open_db(&path, mode)?;
            (file, created)
        };
        Ok((Self { path, file }, created))
    }

    #[cfg(unix)]
    pub(super) fn inode(&self) -> unix::Inode {
        self.file.inode
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn verify_lease(&self) -> Result<(), JournalError> {
        #[cfg(unix)]
        self.file.verify(&self.path)?;
        #[cfg(not(unix))]
        let _ = &self.file;
        Ok(())
    }
}

fn open_db(path: &Path, mode: Open) -> Result<(File, bool), JournalError> {
    let mut opts = db_file();
    opts.read(true).write(true);
    match mode {
        Open::New => Ok((opts.create_new(true).open(path).map_err(storage)?, true)),
        Open::Existing => Ok((opts.open(path).map_err(storage)?, false)),
        Open::Either => match opts.create_new(true).open(path) {
            Ok(db) => Ok((db, true)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                Ok((opts.create_new(false).open(path).map_err(storage)?, false))
            }
            Err(err) => Err(storage(err)),
        },
    }
}

#[cfg(not(target_vendor = "apple"))]
pub(super) fn lock(file: &File) -> Result<(), JournalError> {
    file.try_lock().map_err(|err| match err {
        fs::TryLockError::WouldBlock => JournalError::LeaseHeld,
        fs::TryLockError::Error(err) => storage(err),
    })
}

#[cfg(target_vendor = "apple")]
pub(super) fn lock(file: &File) -> Result<(), JournalError> {
    set_lock(file, libc::F_WRLCK as _).map_err(|err| match err.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => JournalError::LeaseHeld,
        _ => storage(err),
    })
}

#[cfg(target_vendor = "apple")]
fn set_lock(file: &File, kind: libc::c_short) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // Darwin flock conflicts with SQLite's POSIX locks at 0x40000000.
    let range = libc::flock {
        l_start: 0,
        l_len: 1,
        l_pid: 0,
        l_type: kind,
        l_whence: libc::SEEK_SET as _,
    };
    // SAFETY: The descriptor is borrowed and F_OFD_SETLK reads the flock argument.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &raw const range) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub(super) fn verify_path(path: &Path, opened: &fs::Metadata) -> Result<(), crate::JournalError> {
    use std::os::unix::fs::MetadataExt;

    let now = fs::symlink_metadata(path).map_err(storage)?;
    verify_regular(opened)?;
    verify_regular(&now)?;
    if (now.dev(), now.ino()) != (opened.dev(), opened.ino()) {
        return Err(storage(
            "journal path changed or is not a private regular file",
        ));
    }
    Ok(())
}

pub(super) fn verify_regular(meta: &fs::Metadata) -> Result<(), JournalError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(storage("hard-linked journal database"));
        }
    }
    if !meta.is_file() {
        return Err(storage("journal is not a regular file"));
    }
    Ok(())
}

pub(super) fn verify_db(db: &rusqlite::Connection) -> Result<(), crate::JournalError> {
    #[cfg(unix)]
    {
        let mut moved = 0;
        db.file_control(Some("main"), rusqlite::FileControl::HasMoved(&mut moved))
            .map_err(super::sqlite)?;
        if moved != 0 {
            return Err(crate::journal::storage("opened journal inode moved"));
        }
    }
    #[cfg(not(unix))]
    let _ = db;
    Ok(())
}
