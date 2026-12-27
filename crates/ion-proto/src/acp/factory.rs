use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use ion_agent::{Runtime, Session};
use ion_session::sqlite::{create_private_dir, create_private_dir_all};

use crate::{ProtoError, with_cleanup};

type CleanupFuture = Pin<Box<dyn Future<Output = Result<(), ProtoError>> + Send>>;
type Cleanup = Box<dyn FnOnce() -> CleanupFuture + Send + Sync>;
type Build = dyn Fn(
        PathBuf,
        Option<ion_session::sqlite::ReopenState>,
    ) -> Result<(Runtime, Option<Cleanup>), ProtoError>
    + Send
    + Sync;

pub(super) struct Opened {
    pub session: Session,
    cleanup: Option<Cleanup>,
}

impl Opened {
    pub async fn close(self) -> Result<(), ProtoError> {
        let out = crate::stop(self.session).await;
        match self.cleanup {
            Some(cleanup) => with_cleanup(out, cleanup().await),
            None => out,
        }
    }
}

pub struct SessionFactory {
    runtime: Arc<Build>,
    dir: Option<PathBuf>,
    images: bool,
}

impl SessionFactory {
    pub fn new(runtime: Runtime, dir: impl Into<PathBuf>) -> Self {
        Self::with_runtime(Some(dir.into()), move |cwd| {
            let p = (**runtime.profile()).clone().with_cwd(cwd)?;
            Ok(Runtime::new(p))
        })
    }

    pub fn with_runtime(
        dir: Option<PathBuf>,
        runtime: impl Fn(PathBuf) -> Result<Runtime, ProtoError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runtime: Arc::new(move |cwd, _| Ok((runtime(cwd)?, None))),
            dir,
            images: true,
        }
    }

    pub fn with_runtime_cleanup<C, F>(
        dir: Option<PathBuf>,
        runtime: impl Fn(
            PathBuf,
            Option<ion_session::sqlite::ReopenState>,
        ) -> Result<(Runtime, C), ProtoError>
        + Send
        + Sync
        + 'static,
    ) -> Self
    where
        C: FnOnce() -> F + Send + Sync + 'static,
        F: Future<Output = Result<(), ProtoError>> + Send + 'static,
    {
        Self {
            runtime: Arc::new(move |cwd, saved| {
                let (runtime, cleanup) = runtime(cwd, saved)?;
                Ok((runtime, Some(Box::new(move || Box::pin(cleanup())))))
            }),
            dir,
            images: true,
        }
    }

    /// Controls whether the server accepts image blocks in prompts. Enabled by default.
    pub fn with_images(mut self, enabled: bool) -> Self {
        self.images = enabled;
        self
    }

    pub(super) fn images(&self) -> bool {
        self.images
    }

    pub(super) fn saved(&self) -> bool {
        self.dir.is_some()
    }

    pub(super) async fn create(
        &self,
        cwd: PathBuf,
    ) -> Result<(String, PathBuf, Opened), ProtoError> {
        let build = self.runtime.clone();
        let dir = self.dir.clone();
        let (cwd, path, runtime, cleanup) = crate::blocking(move || {
            let cwd = canonical_workspace(&cwd)?;
            let (runtime, cleanup) = build(cwd.clone(), None)?;
            let path = match dir {
                Some(dir) => {
                    allocate(&dir, &cwd).map(|(id, dir)| (id, Some(dir.join("journal.db"))))
                }
                None => id().map(|id| (id, None)),
            };
            Ok((cwd, path, runtime, cleanup))
        })
        .await?;
        finish_open(cleanup, async {
            let (id, path) = path?;
            let session = match path {
                Some(path) => runtime.open_new(path).await,
                None => runtime.open_memory().await,
            }?;
            Ok(((id, cwd), session))
        })
        .await
        .map(|((id, cwd), opened)| (id, cwd, opened))
    }

    pub(super) async fn load(
        &self,
        id: &str,
        cwd: PathBuf,
    ) -> Result<(PathBuf, Opened), ProtoError> {
        if id.is_empty() || id.len() > 96 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(ProtoError::InvalidRequest("invalid session ID"));
        }
        let dir = self
            .dir
            .as_ref()
            .ok_or_else(|| io::Error::other("session storage is disabled"))?
            .join(id);
        let build = self.runtime.clone();
        let (dir, cwd, pinned, saved, runtime, cleanup) = crate::blocking(move || {
            let cwd = canonical_workspace(&cwd)?;
            let pin = pin(&dir, &cwd)?;
            let saved = ion_session::SqliteHistory::open(dir.join("journal.db"))?.reopen_state()?;
            let (runtime, cleanup) = build(cwd.clone(), Some(saved.clone()))?;
            Ok((dir, cwd, pin, saved, runtime, cleanup))
        })
        .await?;
        let ((), opened) = finish_open(cleanup, async {
            let session = runtime.open_existing(dir.join("journal.db")).await?;
            Ok(((), session))
        })
        .await?;
        let workspace = cwd.clone();
        let verified = async {
            let after = opened.session.reopen_state().await?;
            if after.head.session != saved.head.session
                || after.head.rev != saved.head.rev
                || after.model != saved.model
                || after.workspace != saved.workspace
                || after.head.active.is_some() != saved.head.active.is_some()
            {
                return Err(io::Error::other("saved session binding changed while opening").into());
            }
            crate::blocking(move || {
                let after = pin(&dir, &workspace)?;
                if after != pinned {
                    return Err(
                        io::Error::other("saved session binding changed while opening").into(),
                    );
                }
                Ok(())
            })
            .await
        }
        .await;
        if let Err(err) = verified {
            return with_cleanup(Err(err), opened.close().await);
        }
        Ok((cwd, opened))
    }
}

async fn finish_open<T>(
    cleanup: Option<Cleanup>,
    open: impl Future<Output = Result<(T, Session), ProtoError>>,
) -> Result<(T, Opened), ProtoError> {
    match open.await {
        Ok((out, session)) => Ok((out, Opened { session, cleanup })),
        Err(err) => match cleanup {
            Some(cleanup) => with_cleanup(Err(err), cleanup().await),
            None => Err(err),
        },
    }
}

fn id() -> io::Result<String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Ok(format!(
        "{:x}-{:x}-{n:x}",
        now.as_nanos(),
        std::process::id()
    ))
}

fn canonical_workspace(cwd: &Path) -> io::Result<PathBuf> {
    let cwd = cwd.canonicalize()?;
    if !cwd.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "cwd is not a directory",
        ));
    }
    Ok(cwd)
}

const CWD_LIMIT: u64 = 16 * 1024;

fn allocate(dir: &Path, cwd: &Path) -> io::Result<(String, PathBuf)> {
    create_private_dir_all(dir)?;
    loop {
        let id = id()?;
        let path = dir.join(&id);
        match create_private_dir(&path) {
            Ok(()) => {
                if let Err(err) = bind(&path, cwd).and_then(|()| sync_dir(dir)) {
                    let _ = fs::remove_dir_all(&path);
                    return Err(err);
                }
                return Ok((id, path));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}

fn bind(dir: &Path, cwd: &Path) -> io::Result<()> {
    let bytes = cwd.as_os_str().as_encoded_bytes();
    if bytes.len() as u64 > CWD_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace path is too long",
        ));
    }
    let tmp = dir.join("cwd.tmp");
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.write(true).create_new(true).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, dir.join("cwd"))?;
    sync_dir(dir)
}

fn verify(dir: &Path, cwd: &Path) -> io::Result<Identity> {
    let path = dir.join("cwd");
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid session cwd binding");
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid());
    }
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = opts.read(true).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > CWD_LIMIT {
        return Err(invalid());
    }
    let mut buf = Vec::new();
    file.take(CWD_LIMIT + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > CWD_LIMIT {
        return Err(invalid());
    }
    if buf != cwd.as_os_str().as_encoded_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cwd must match the saved session workspace",
        ));
    }
    Ok(identity(&meta))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn pin(dir: &Path, cwd: &Path) -> io::Result<[Identity; 2]> {
    let meta = fs::symlink_metadata(dir)?;
    let before = identity(&meta);
    if !meta.is_dir() {
        return Err(io::Error::other("invalid saved session directory"));
    }
    let path = dir.join("cwd");
    let binding = identity(&fs::symlink_metadata(&path)?);
    let opened = verify(dir, cwd)?;
    if opened != binding
        || identity(&fs::symlink_metadata(dir)?) != before
        || identity(&fs::symlink_metadata(path)?) != binding
    {
        return Err(io::Error::other("saved session binding changed"));
    }
    Ok([before, binding])
}

type Identity = (u64, Option<SystemTime>, u64, u64);

fn identity(meta: &fs::Metadata) -> Identity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let (dev, ino) = (meta.dev(), meta.ino());
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    // SQLite may create sidecars and update the directory timestamp on open.
    let (len, modified) = if meta.is_dir() {
        (0, None)
    } else {
        (meta.len(), meta.modified().ok())
    };
    (len, modified, dev, ino)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_open_keeps_the_journal_error_when_cleanup_also_fails() {
        let cleanup: Cleanup = Box::new(|| Box::pin(async { Err(ProtoError::Timeout("cleanup")) }));
        let out = finish_open::<()>(Some(cleanup), async {
            Err(ion_session::JournalError::Fenced.into())
        })
        .await;
        let Err(ProtoError::WithCleanup { primary, cleanup }) = out else {
            panic!("expected both failures");
        };
        assert!(matches!(
            *primary,
            ProtoError::Journal(ion_session::JournalError::Fenced)
        ));
        assert!(matches!(*cleanup, ProtoError::Timeout("cleanup")));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_binding_pins_the_directory_and_binding_inode() {
        let root = std::env::temp_dir().join(format!("ion-acp-pin-{}", std::process::id()));
        create_private_dir(&root).unwrap();
        let old = root.join("old");
        let path = root.join("session");
        let cwd = root.canonicalize().unwrap();
        create_private_dir(&path).unwrap();
        bind(&path, &cwd).unwrap();
        let before = pin(&path, &cwd).unwrap();
        fs::rename(&path, &old).unwrap();
        std::os::unix::fs::symlink(&old, &path).unwrap();
        assert!(pin(&path, &cwd).is_err());
        fs::remove_file(&path).unwrap();
        create_private_dir(&path).unwrap();
        bind(&path, &cwd).unwrap();
        assert_ne!(pin(&path, &cwd).unwrap(), before);
        fs::remove_dir_all(root).unwrap();
    }
}
