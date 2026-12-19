use super::{AuthError, AuthStore, Document};
use crate::file::nofollow;
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

const LIMIT: u64 = 256 * 1024;

impl AuthStore {
    pub(super) fn remove(&self, doc: &Document, removed: bool) -> Result<bool, AuthError> {
        if doc.openai_codex.is_none() && doc.api_keys.is_empty() {
            match fs::remove_file(self.home.path().join("auth.json")) {
                Ok(()) => self.sync_dir()?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        } else if removed {
            self.save(doc)?;
        }
        Ok(removed)
    }

    pub(super) fn read(&self) -> Result<Document, AuthError> {
        let path = self.home.path().join("auth.json");
        match path.symlink_metadata() {
            Ok(meta) => check_file(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::empty()),
            Err(_) => return Err(AuthError::UnsafeStorage("cannot inspect auth.json")),
        }
        let file = match open_options().read(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::empty()),
            Err(_) => return Err(AuthError::UnsafeStorage("cannot open auth.json")),
        };
        let meta = file
            .metadata()
            .map_err(|_| AuthError::UnsafeStorage("cannot inspect auth.json"))?;
        check_file(&meta)?;
        let mut buf = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut buf)
            .map_err(|_| AuthError::UnsafeStorage("cannot read auth.json"))?;
        if buf.len() as u64 > LIMIT {
            return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
        }
        let doc: Document = serde_json::from_slice(&buf)
            .map_err(|_| AuthError::UnsafeStorage("invalid auth.json"))?;
        doc.validate()?;
        Ok(doc)
    }

    fn lock_file(&self, create: bool) -> Result<File, AuthError> {
        let path = self.home.path().join("auth.lock");
        match path.symlink_metadata() {
            Ok(meta) => check_file(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut opts = open_options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.read(true).write(true).create(create).open(path)?;
        check_file(&file.metadata()?)?;
        Ok(file)
    }

    // Status must not wait on a network redemption or create files.
    pub(super) fn refresh_busy(&self) -> Result<bool, AuthError> {
        match self.lock_file(false) {
            Ok(file) => Ok(!try_lock(&file)?),
            Err(AuthError::Storage(err)) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(super) async fn lock(&self) -> Result<File, AuthError> {
        let store = self.clone();
        let file = tokio::task::spawn_blocking(move || {
            ion_session::sqlite::create_private_dir_all(store.home.path())?;
            store.lock_file(true)
        })
        .await
        .map_err(|_| io::Error::other("auth lock task failed"))??;
        // A blocking lock cannot be cancelled and can pin a runtime worker
        // even after the caller has stopped waiting for another process.
        while !try_lock(&file)? {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(file)
    }

    pub(super) fn save(&self, doc: &Document) -> Result<(), AuthError> {
        doc.validate()?;
        let buf = serde_json::to_vec(doc)
            .map_err(|_| AuthError::UnsafeStorage("cannot encode auth.json"))?;
        if buf.len() as u64 > LIMIT {
            return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(self.home.path())?;
        let meta = tmp.as_file().metadata()?;
        check_file(&meta)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o777 != 0o600 {
                return Err(AuthError::UnsafeStorage(
                    "temporary auth file must have mode 0600",
                ));
            }
        }
        tmp.write_all(&buf)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.home.path().join("auth.json"))
            .map_err(|err| err.error)?;
        self.sync_dir()
    }

    fn sync_dir(&self) -> Result<(), AuthError> {
        sync_dir(self.home.path())?;
        Ok(())
    }
}

fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Windows only supports flushing a directory via the volume, not its handle.
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::File::open(path)?.sync_all()
}

fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

fn open_options() -> OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut opts = nofollow();
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        opts
    }
    #[cfg(not(windows))]
    nofollow()
}

fn check_file(meta: &Metadata) -> Result<(), AuthError> {
    if !meta.is_file() {
        return Err(AuthError::UnsafeStorage("auth files must be regular files"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must not be reparse points",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 || meta.mode() & 0o077 != 0 {
            return Err(AuthError::UnsafeStorage(
                "auth files must be private and not hard-linked",
            ));
        }
    }
    if meta.len() > LIMIT {
        return Err(AuthError::UnsafeStorage("auth file exceeds 256 KiB"));
    }
    Ok(())
}
