use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Mutex, MutexGuard},
};

use super::{Open, lock, open_db, storage, verify_path, verify_regular};
use crate::JournalError;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::sqlite) struct Inode(u64, u64);

impl From<&Metadata> for Inode {
    fn from(meta: &Metadata) -> Self {
        Self(meta.dev(), meta.ino())
    }
}

#[derive(Default)]
struct Handles {
    writer: bool,
    readers: usize,
    parked: Vec<File>,
}

static OPEN: Mutex<BTreeMap<Inode, Handles>> = Mutex::new(BTreeMap::new());

fn handles() -> MutexGuard<'static, BTreeMap<Inode, Handles>> {
    OPEN.lock().unwrap_or_else(|err| err.into_inner())
}

pub(in crate::sqlite) struct Reader(Inode);

impl Reader {
    pub(in crate::sqlite) fn inode(&self) -> Inode {
        self.0
    }

    pub(in crate::sqlite) fn register(meta: &Metadata) -> Self {
        let inode = Inode::from(meta);
        handles().entry(inode).or_default().readers += 1;
        Self(inode)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut open = handles();
        if let Some(h) = open.get_mut(&self.0) {
            h.readers -= 1;
            if h.readers == 0 && !h.writer {
                open.remove(&self.0);
            }
        }
    }
}

pub(super) struct Writer {
    pub(super) inode: Inode,
    file: Option<File>,
}

impl Writer {
    pub(super) fn open(path: &Path, mode: Open) -> Result<(Self, bool), JournalError> {
        let mut open = handles();
        let parked = match fs::symlink_metadata(path) {
            Ok(meta) if !matches!(mode, Open::New) => {
                verify_regular(&meta)?;
                match open.get_mut(&Inode::from(&meta)) {
                    Some(h) if h.writer => return Err(JournalError::LeaseHeld),
                    Some(h) => h.parked.pop(),
                    None => None,
                }
            }
            Ok(_) => None,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(storage(err)),
        };
        let (file, created) = match parked {
            Some(file) => (file, false),
            None => open_db(path, mode)?,
        };
        let meta = file.metadata().map_err(storage)?;
        let inode = Inode::from(&meta);
        let res = verify_path(path, &meta).and_then(|()| lock(&file));
        if let Err(err) = res {
            if let Some(h) = open.get_mut(&inode) {
                h.parked.push(file);
            }
            return Err(err);
        }
        open.entry(inode).or_default().writer = true;
        Ok((
            Self {
                inode,
                file: Some(file),
            },
            created,
        ))
    }

    pub(super) fn verify(&self, path: &Path) -> Result<(), JournalError> {
        let file = self.file.as_ref().ok_or(JournalError::Fenced)?;
        verify_path(path, &file.metadata().map_err(storage)?)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let mut open = handles();
        if let Some(h) = open.get_mut(&self.inode) {
            h.writer = false;
            // Closing any descriptor can drop this process's SQLite POSIX locks.
            // Unlock before closing so a concurrently fork()-ing child cannot hold the OFD/flock lock until exec().
            if let Some(file) = self.file.take() {
                #[cfg(target_vendor = "apple")]
                let _ = super::set_lock(&file, libc::F_UNLCK as _);
                #[cfg(not(target_vendor = "apple"))]
                let _ = file.unlock();
                if h.readers == 0 {
                    open.remove(&self.inode);
                } else {
                    h.parked.push(file);
                }
            } else if h.readers == 0 {
                open.remove(&self.inode);
            }
        }
    }
}
