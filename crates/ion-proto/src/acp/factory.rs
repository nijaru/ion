use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use ion_core::sqlite::{create_private_dir, create_private_dir_all};
use ion_runtime::{Runtime, RuntimeProfile, Session};

use crate::ProtoError;

pub struct SessionFactory {
    runtime: Box<dyn Fn(PathBuf) -> Result<Runtime, ProtoError> + Send + Sync>,
    dir: Option<PathBuf>,
}

impl SessionFactory {
    pub fn new(runtime: Runtime, dir: impl Into<PathBuf>) -> Self {
        Self::with_runtime(Some(dir.into()), move |cwd| {
            let p = runtime.profile();
            Ok(Runtime::new(RuntimeProfile {
                provider: p.provider.clone(),
                model: p.model.clone(),
                system: p.system.clone(),
                effort: p.effort,
                max_output: p.max_output,
                context: p.context.clone(),
                tools: p.tools.clone(),
                hooks: p.hooks.clone(),
                cwd,
                clock: p.clock.clone(),
            }))
        })
    }

    pub fn with_runtime(
        dir: Option<PathBuf>,
        runtime: impl Fn(PathBuf) -> Result<Runtime, ProtoError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runtime: Box::new(runtime),
            dir,
        }
    }

    pub(super) fn saved(&self) -> bool {
        self.dir.is_some()
    }

    pub(super) async fn create(
        &self,
        cwd: PathBuf,
    ) -> Result<(String, PathBuf, Session), ProtoError> {
        let cwd = canonical_workspace(&cwd)?;
        let runtime = (self.runtime)(cwd.clone())?;
        let Some(dir) = self.dir.clone() else {
            return Ok((id()?, cwd, runtime.open_memory().await?));
        };
        let bound = cwd.clone();
        let (id, dir) = crate::blocking(move || Ok(allocate(&dir, &bound)?)).await?;
        let session = runtime.open_or_create(dir.join("journal.db")).await?;
        Ok((id, cwd, session))
    }

    pub(super) async fn load(
        &self,
        id: &str,
        cwd: PathBuf,
    ) -> Result<(PathBuf, Session), ProtoError> {
        if id.is_empty() || id.len() > 96 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session ID").into());
        }
        let dir = self
            .dir
            .as_ref()
            .ok_or_else(|| io::Error::other("session storage is disabled"))?
            .join(id);
        let (dir, cwd) = crate::blocking(move || {
            let cwd = canonical_workspace(&cwd)?;
            verify(&dir, &cwd)?;
            Ok((dir, cwd))
        })
        .await?;
        let session = (self.runtime)(cwd.clone())?
            .open_existing(dir.join("journal.db"))
            .await?;
        Ok((cwd, session))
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

fn verify(dir: &Path, cwd: &Path) -> io::Result<()> {
    let path = dir.join("cwd");
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid session cwd binding");
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid());
    }
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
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
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
